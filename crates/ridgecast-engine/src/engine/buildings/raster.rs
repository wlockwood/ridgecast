//! Closed OSM building ways. Pixel centres use the even-odd fill rule.
//! Missing pixels mean unknown, never measured clear ground.
use super::{Area, SIDE, Surface, check};
use serde::{
    Deserialize, Deserializer,
    de::{self, SeqAccess, Visitor},
};
use std::{collections::HashSet, sync::atomic::AtomicBool};

#[derive(Deserialize)]
struct Response {
    remark: Option<String>,
    #[serde(deserialize_with = "ways")]
    elements: Vec<Way>,
}
#[derive(Deserialize)]
struct Way {
    #[serde(rename = "type")]
    kind: String,
    id: u64,
    tags: Tags,
    #[serde(deserialize_with = "points")]
    geometry: Vec<Point>,
}
#[derive(Deserialize)]
struct Tags {
    building: String,
    height: Option<String>,
    #[serde(rename = "building:levels")]
    levels: Option<String>,
}
#[derive(Deserialize, Clone, Copy, PartialEq)]
struct Point {
    lat: f64,
    lon: f64,
}

// Bound expansion during deserialization, including pathological arrays of
// tiny objects. The separate wire limit also constrains strings and nesting.
struct Limited<T, const N: usize>(std::marker::PhantomData<T>);
impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for Limited<T, N> {
    type Value = Vec<T>;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "at most {N} entries")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Self::Value, A::Error> {
        let mut out = Vec::new();
        while let Some(v) = a.next_element()? {
            if out.len() == N {
                return Err(de::Error::custom(
                    "Building query too large. Choose a smaller area.",
                ));
            }
            out.push(v);
        }
        Ok(out)
    }
}
fn ways<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Way>, D::Error> {
    d.deserialize_seq(Limited::<Way, 10_000>(std::marker::PhantomData))
}
fn points<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Point>, D::Error> {
    d.deserialize_seq(Limited::<Point, 2048>(std::marker::PhantomData))
}

impl Tags {
    fn metres(&self) -> (f32, usize) {
        let number = |s: &str| {
            s.trim()
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite() && *v > 0.)
        };
        if let Some(value) = self.height.as_ref() {
            let s = value.trim();
            let m = if let Some(v) = s.strip_suffix("ft").or_else(|| s.strip_suffix('\'')) {
                number(v).map(|n| n * 0.3048)
            } else {
                number(s.strip_suffix('m').unwrap_or(s))
            };
            if let Some(h) = m.filter(|v| (0.1..=1000.).contains(v)) {
                return (h, 0);
            }
        }
        if let Some(n) = self
            .levels
            .as_deref()
            .and_then(number)
            .filter(|v| *v <= 300. && v.fract() == 0.)
        {
            return (3. * n, 1);
        }
        (6., 2)
    }
}

pub(super) fn rasterize(
    bytes: &[u8],
    area: Area,
    key: [u8; 32],
    cancel: &AtomicBool,
) -> Result<Surface, String> {
    check(cancel)?;
    let data: Response =
        serde_json::from_slice(bytes).map_err(|e| format!("Invalid Overpass data · {e}"))?;
    if data.remark.is_some() {
        return Err(
            "Overpass reported an error or incomplete response. Try a smaller area.".into(),
        );
    }
    let mut surface = Surface {
        area,
        key,
        heights: vec![0f32; SIDE * SIDE],
        counts: [0; 3],
        skipped: 0,
    };
    let mut seen = HashSet::new();
    let mut budget = 12_000_000usize;
    for way in data.elements {
        check(cancel)?;
        if way.kind != "way" || way.id == 0 || !seen.insert(way.id) {
            return Err("Invalid or duplicate building way.".into());
        }
        if way.tags.building == "no"
            || way.tags.building.is_empty()
            || way.geometry.len() < 4
            || way.geometry.first() != way.geometry.last()
        {
            surface.skipped += 1;
            continue;
        }
        let (height, source) = way.tags.metres();
        let mut points = Vec::with_capacity(way.geometry.len());
        let mut min = SIDE;
        let mut max = 0;
        for p in way.geometry {
            if !(-90.0..=90.).contains(&p.lat) || !(-180.0..=180.).contains(&p.lon) {
                return Err("Out-of-range building vertex.".into());
            }
            let (x, y) = area.coordinates(p.lat, p.lon);
            min = min.min(y as usize);
            max = max.max((y.ceil() as usize).min(SIDE));
            points.push((x, y));
        }
        if points
            .windows(2)
            .any(|w| (w[0].0 - w[1].0).abs() > SIDE as f64 * 10.)
        {
            surface.skipped += 1;
            continue;
        }
        let mut crossings = Vec::new();
        let mut used = false;
        for row in min..max {
            check(cancel)?;
            budget = budget
                .checked_sub(points.len())
                .ok_or("Building scan too complex. Reduce area.")?;
            crossings.clear();
            let y = row as f64 + 0.5;
            for edge in points.windows(2) {
                let [(ax, ay), (bx, by)] = [edge[0], edge[1]];
                if (ay > y) != (by > y) {
                    let x = ax + (bx - ax) * (y - ay) / (by - ay);
                    crossings.push(((x - 0.5).ceil() as usize).min(SIDE));
                }
            }
            crossings.sort_unstable();
            let (pairs, remainder) = crossings.as_chunks::<2>();
            if !remainder.is_empty() {
                return Err("Unpaired building edge crossing.".into());
            }
            for pair in pairs {
                let width = pair[1] - pair[0];
                budget = budget
                    .checked_sub(width)
                    .ok_or("Building fill too expensive. Reduce area.")?;
                let i = row * SIDE + pair[0];
                for cell in &mut surface.heights[i..i + width] {
                    *cell = cell.max(height);
                }
                used |= width > 0;
            }
        }
        if used {
            surface.counts[source] += 1;
        } else {
            surface.skipped += 1;
        }
    }
    Ok(surface)
}
