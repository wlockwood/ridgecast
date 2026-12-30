//! Horizontal reprojection with explicit degree/radian and source-unit boundaries.
//! Elevations never pass through PROJ: their independently declared scale is applied by readers.
use super::super::{SurfaceError, SurfaceErrorCode, SurfaceResult};
use proj4rs::{Proj, adaptors::transform_vertex_2d};

fn invalid(detail: impl std::fmt::Display) -> SurfaceError {
    SurfaceError::new(SurfaceErrorCode::PdalFailed, format!("LiDAR CRS: {detail}"))
}

pub(crate) struct Transform {
    source: Proj,
    geographic: Proj,
}
impl Transform {
    pub(crate) fn new(epsg: u32) -> SurfaceResult<Self> {
        let epsg = match epsg {
            3785 | 900_913 | 102_100 | 102_113 => 3857,
            code => code,
        };
        let code = u16::try_from(epsg).map_err(|_| invalid("unsupported EPSG code"))?;
        let source = Proj::from_epsg_code(code).map_err(invalid)?;
        if source.is_geocent() || !source.to_meter().is_finite() || source.to_meter() <= 0.0 {
            return Err(invalid("unsupported horizontal coordinate system or units"));
        }
        Ok(Self {
            source,
            geographic: Proj::from_epsg_code(4326).map_err(invalid)?,
        })
    }
    /// Source XY (in its EPSG-defined units) to longitude/latitude degrees.
    pub(crate) fn to_wgs84(&self, x: f64, y: f64) -> SurfaceResult<(f64, f64)> {
        if !x.is_finite() || !y.is_finite() {
            return Err(invalid("non-finite coordinate"));
        }
        let input = if self.source.is_latlong() {
            (x.to_radians(), y.to_radians())
        } else {
            (x, y)
        };
        let (lon, lat) =
            transform_vertex_2d(&self.source, &self.geographic, input).map_err(invalid)?;
        let (lon, lat) = (lon.to_degrees(), lat.to_degrees());
        if !(-180.0..=180.0).contains(&lon) || !(-90.0..=90.0).contains(&lat) {
            return Err(invalid("inverse projection is outside geographic bounds"));
        }
        Ok((lon, lat))
    }
    pub(crate) fn to_source(&self, lon: f64, lat: f64) -> SurfaceResult<(f64, f64)> {
        if !(-180.0..=180.0).contains(&lon) || !(-90.0..=90.0).contains(&lat) {
            return Err(invalid("invalid longitude/latitude"));
        }
        let (x, y) = transform_vertex_2d(
            &self.geographic,
            &self.source,
            (lon.to_radians(), lat.to_radians()),
        )
        .map_err(invalid)?;
        let (x, y) = if self.source.is_latlong() {
            (x.to_degrees(), y.to_degrees())
        } else {
            (x, y)
        };
        if !x.is_finite() || !y.is_finite() {
            return Err(invalid("non-finite projected coordinate"));
        }
        Ok((x, y))
    }
}

/// Small per-worker cache for the Copy source-CRS descriptor used by legacy EPT planning.
/// Projection construction belongs outside the point loop; at most four definitions are retained.
pub(crate) fn cached_to_wgs84(epsg: u32, x: f64, y: f64) -> SurfaceResult<(f64, f64)> {
    thread_local! { static CACHE: std::cell::RefCell<Vec<(u32,Transform)>> = const { std::cell::RefCell::new(Vec::new()) }; }
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let index = match cache.iter().position(|(code, _)| *code == epsg) {
            Some(index) => index,
            None => {
                let transform = Transform::new(epsg)?;
                if cache.len() >= 4 {
                    cache.remove(0);
                }
                cache.push((epsg, transform));
                cache.len() - 1
            }
        };
        cache[index].1.to_wgs84(x, y)
    })
}

/// Read an authority attached to the horizontal CRS itself. Inner datum/ellipsoid authorities
/// are deliberately ignored. Compound WKT uses the authority of its horizontal child.
pub(crate) fn wkt_epsg(wkt: &str) -> SurfaceResult<Option<u32>> {
    let (name, body) = root(wkt)?;
    if name.eq_ignore_ascii_case("COMPD_CS") || name.eq_ignore_ascii_case("COMPOUNDCRS") {
        for (name, node) in children(body)? {
            if horizontal(name) {
                return wkt_epsg(node);
            }
        }
        return Ok(None);
    }
    if !horizontal(name) {
        return Ok(None);
    }
    for (name, node) in children(body)? {
        if name.eq_ignore_ascii_case("AUTHORITY") || name.eq_ignore_ascii_case("ID") {
            let (_, body) = root(node)?;
            let mut values = body.split(',');
            if values
                .next()
                .is_some_and(|v| v.trim().trim_matches('"').eq_ignore_ascii_case("EPSG"))
            {
                return values
                    .next()
                    .map(|v| v.trim().trim_matches('"').parse().map_err(invalid))
                    .transpose();
            }
        }
    }
    Ok(None)
}
fn horizontal(name: &str) -> bool {
    [
        "PROJCS",
        "PROJCRS",
        "GEOGCS",
        "GEOGCRS",
        "GEODCRS",
        "GEOGRAPHICCRS",
    ]
    .iter()
    .any(|n| name.eq_ignore_ascii_case(n))
}

/// Vertical-only EPSG definitions are absent from crs-definitions' projection table. Read
/// their unit from a compound definition that explicitly embeds that vertical authority.
/// These are scale conversions only; no orthometric/ellipsoidal datum shift is performed.
pub(crate) fn vertical_epsg_scale(code: u32) -> SurfaceResult<Option<f64>> {
    let compound = match code {
        5703 => 5498, // NAD83 + NAVD88 height
        5702 => 7406, // NAD27 + NGVD29 height (US survey feet)
        6360 => 8714, // NAD83 / California zone 1 + NAVD88 height (US survey feet)
        3855 => 6871, // WGS84 / Pseudo-Mercator + EGM2008 geoid height
        5701 => 7405, // British National Grid + ODN height
        _ => return Ok(None),
    };
    let definition = crs_definitions::from_code(compound)
        .ok_or_else(|| invalid("missing vertical CRS definition"))?;
    wkt_vertical_scale(definition.wkt)
}

/// Only a vertical CRS's explicit linear unit establishes a Z scale. A projected horizontal
/// UNIT does not establish elevation units (US surveys commonly mix horizontal feet and Z metres).
pub(crate) fn wkt_vertical_scale(wkt: &str) -> SurfaceResult<Option<f64>> {
    let (name, body) = root(wkt)?;
    if name.eq_ignore_ascii_case("VERT_CS") || name.eq_ignore_ascii_case("VERTCRS") {
        for (name, node) in children(body)? {
            if name.eq_ignore_ascii_case("AXIS") {
                let (_, axis) = root(node)?;
                if axis
                    .split(',')
                    .nth(1)
                    .is_some_and(|value| value.trim().eq_ignore_ascii_case("down"))
                {
                    return Err(invalid("depth axes require an explicit height conversion"));
                }
            }
        }
        return vertical_unit(body);
    }
    if name.eq_ignore_ascii_case("COMPD_CS") || name.eq_ignore_ascii_case("COMPOUNDCRS") {
        for (name, node) in children(body)? {
            if name.eq_ignore_ascii_case("VERT_CS") || name.eq_ignore_ascii_case("VERTCRS") {
                return wkt_vertical_scale(node);
            }
        }
    }
    if horizontal(name) {
        for (name, node) in children(body)? {
            if name.eq_ignore_ascii_case("AXIS") {
                let (_, axis) = root(node)?;
                if axis
                    .split(',')
                    .nth(1)
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("up"))
                    && let Some(scale) = vertical_unit(axis)?
                {
                    return Ok(Some(scale));
                }
            }
        }
    }
    Ok(None)
}
fn vertical_unit(body: &str) -> SurfaceResult<Option<f64>> {
    for (name, node) in children(body)? {
        if name.eq_ignore_ascii_case("LENGTHUNIT") || name.eq_ignore_ascii_case("UNIT") {
            let (_, body) = root(node)?;
            let scale: f64 = body
                .split(',')
                .nth(1)
                .ok_or_else(|| invalid("missing vertical unit factor"))?
                .trim()
                .parse()
                .map_err(invalid)?;
            if !scale.is_finite() || scale <= 0.0 {
                return Err(invalid("invalid vertical unit factor"));
            }
            return Ok(Some(scale));
        }
        if name.eq_ignore_ascii_case("AXIS") {
            let (_, body) = root(node)?;
            if let Some(scale) = vertical_unit(body)? {
                return Ok(Some(scale));
            }
        }
    }
    Ok(None)
}
fn root(text: &str) -> SurfaceResult<(&str, &str)> {
    let text = text.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    let start = text.find('[').ok_or_else(|| invalid("malformed WKT"))?;
    if !text.ends_with(']') {
        return Err(invalid("malformed WKT"));
    }
    Ok((text[..start].trim(), &text[start + 1..text.len() - 1]))
}
/// Borrow direct child nodes while skipping quoted strings and deeper descendants. The WKT
/// is bounded by the metadata reader; nesting is capped independently before any recursion.
fn children(text: &str) -> SurfaceResult<Vec<(&str, &str)>> {
    let bytes = text.as_bytes();
    let mut result = Vec::new();
    let mut index = 0;
    let mut token = 0;
    let mut quoted = false;
    let mut depth = 0u16;
    let mut start = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => {
                quoted = !quoted;
            }
            b'[' if !quoted => {
                if depth == 0 {
                    let mut n = index;
                    while n > 0 && bytes[n - 1].is_ascii_whitespace() {
                        n -= 1;
                    }
                    token = n;
                    while token > 0
                        && (bytes[token - 1].is_ascii_alphanumeric() || bytes[token - 1] == b'_')
                    {
                        token -= 1;
                    }
                    start = index;
                }
                depth = depth
                    .checked_add(1)
                    .filter(|d| *d <= 64)
                    .ok_or_else(|| invalid("WKT nesting is too deep"))?;
            }
            b']' if !quoted => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| invalid("unbalanced WKT"))?;
                if depth == 0 {
                    if result.len() >= 4096 {
                        return Err(invalid("too many WKT nodes"));
                    }
                    result.push((text[token..start].trim(), &text[token..=index]));
                }
            }
            _ => {}
        }
        index += 1;
    }
    if quoted || depth != 0 {
        return Err(invalid("unbalanced WKT"));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn state_plane_survey_feet_and_metres_are_independent() {
        let feet = Transform::new(2926).unwrap();
        let metres = Transform::new(32148).unwrap();
        let a = feet.to_source(-122.3, 47.6).unwrap();
        let b = metres.to_source(-122.3, 47.6).unwrap();
        assert!((a.0 * 1200.0 / 3937.0 - b.0).abs() < 0.001);
        assert!((a.1 * 1200.0 / 3937.0 - b.1).abs() < 0.001);
        let (lon, lat) = feet.to_wgs84(a.0, a.1).unwrap();
        assert!((lon + 122.3).abs() < 1e-7 && (lat - 47.6).abs() < 1e-7);
    }
    #[test]
    fn geographic_uses_degrees_at_the_boundary() {
        let transform = Transform::new(4326).unwrap();
        let (lon, lat) = transform.to_wgs84(-122.3, 47.6).unwrap();
        assert!((lon + 122.3).abs() < 1e-10 && (lat - 47.6).abs() < 1e-10);
        assert!(transform.to_wgs84(f64::INFINITY, 0.0).is_err());
    }
    #[test]
    fn outer_authority_does_not_pick_the_ellipsoid_or_vertical_crs() {
        let wkt = r#"COMPD_CS["survey",PROJCS["WA",GEOGCS["NAD83",DATUM["D",SPHEROID["GRS",1,2,AUTHORITY["EPSG","7019"]],AUTHORITY["EPSG","6269"]]],UNIT["Foot_US",0.3048006096],AUTHORITY["EPSG","2926"]],VERT_CS["NAVD88",UNIT["metre",1],AUTHORITY["EPSG","5703"]]]"#;
        assert_eq!(wkt_epsg(wkt).unwrap(), Some(2926));
        assert_eq!(wkt_vertical_scale(wkt).unwrap(), Some(1.0));
        assert_eq!(
            wkt_epsg(r#"PROJCS["x",GEOGCS["y",AUTHORITY["EPSG","4269"]]]"#).unwrap(),
            None
        );
        assert!(wkt_epsg("PROJCS[broken").is_err());
    }
    #[test]
    fn vertical_epsg_authorities_retain_their_own_declared_units() {
        assert_eq!(vertical_epsg_scale(5703).unwrap(), Some(1.0));
        assert!((vertical_epsg_scale(5702).unwrap().unwrap() - 1200.0 / 3937.0).abs() < 1e-14);
        assert!((vertical_epsg_scale(6360).unwrap().unwrap() - 1200.0 / 3937.0).abs() < 1e-14);
        assert_eq!(vertical_epsg_scale(2926).unwrap(), None);
    }
}
