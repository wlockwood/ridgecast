//! Spatial selection in Indiana's official statewide COPC bucket.
use super::*;

fn list(
    base: &str,
    prefix: &str,
    directories: bool,
    first: bool,
    session: &mut Session<'_>,
) -> SurfaceResult<Vec<String>> {
    let mut token = None::<String>;
    let mut seen = HashSet::new();
    let mut values = Vec::new();
    loop {
        let mut url =
            reqwest::Url::parse(base).map_err(|_| failure("Invalid Indiana bucket URL"))?;
        url.set_query(None);
        url.query_pairs_mut()
            .append_pair("list-type", "2")
            .append_pair("prefix", prefix)
            .append_pair("max-keys", if first { "1" } else { "1000" });
        if directories {
            url.query_pairs_mut().append_pair("delimiter", "/");
        }
        if let Some(token) = &token {
            url.query_pairs_mut()
                .append_pair("continuation-token", token);
        }
        let page = session.text(url.as_str())?;
        if !page.contains("<ListBucketResult") {
            return Err(failure("Indiana bucket omitted ListObjectsV2 inventory"));
        }
        let (element, field) = if directories {
            ("<CommonPrefixes>", "Prefix")
        } else {
            ("<Contents>", "Key")
        };
        values.extend(
            page.split(element)
                .skip(1)
                .filter_map(|entry| indexes::tag(entry, field)),
        );
        if values.len() > MAX_ASSETS {
            return Err(bounded("Indiana prefix inventory exceeds limit"));
        }
        if first || indexes::tag(&page, "IsTruncated").as_deref() == Some("false") {
            return Ok(values);
        }
        if indexes::tag(&page, "IsTruncated").as_deref() != Some("true") {
            return Err(failure("Indiana inventory omitted completeness"));
        }
        let next = indexes::tag(&page, "NextContinuationToken")
            .ok_or_else(|| failure("Indiana inventory omitted continuation token"))?;
        if !seen.insert(next.clone()) {
            return Err(failure("Indiana inventory pagination cycle"));
        }
        token = Some(next);
    }
}
fn year(milliseconds: i64) -> Option<u16> {
    let mut days = milliseconds.checked_div(86_400_000)?;
    if days < 0 {
        return None;
    }
    for year in 1970..=2100 {
        let count = if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) {
            366
        } else {
            365
        };
        if days < count {
            return Some(year as u16);
        }
        days -= count;
    }
    None
}
struct Grid {
    tag: String,
    epsg: u32,
    scale: Option<f64>,
    datum: Option<String>,
}
fn calibrate(key: &str, value: &Value) -> SurfaceResult<Grid> {
    static NAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^((?i:in)\d{4}_)(\d{4})(\d{4})_[^/]+\.copc\.laz$")
            .expect("constant Indiana tile name pattern")
    });
    static AUTHORITY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"AUTHORITY\["EPSG","(\d+)"\]"#)
            .expect("constant EPSG authority pattern")
    });
    let file = key.rsplit('/').next().unwrap_or_default();
    let name = NAME
        .captures(file)
        .ok_or_else(|| failure("Indiana branch uses an unrecognized tile naming grid"))?;
    let metadata = value
        .get("metadata")
        .ok_or_else(|| failure("Indiana tile omitted metadata"))?;
    let coordinate = |field: &str| {
        metadata
            .get(field)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .ok_or_else(|| failure("Indiana tile omitted finite projected bounds"))
    };
    let minx = coordinate("minx")?;
    let miny = coordinate("miny")?;
    let maxx = coordinate("maxx")?;
    let maxy = coordinate("maxy")?;
    let x = name[2]
        .parse::<u32>()
        .map_err(|_| failure("Invalid Indiana tile X"))? as f64
        * 1000.;
    let y = name[3]
        .parse::<u32>()
        .map_err(|_| failure("Invalid Indiana tile Y"))? as f64
        * 1000.;
    if (x - minx).abs() > 0.05
        || (y - miny).abs() > 0.05
        || (maxx - minx - 5000.).abs() > 0.05
        || (maxy - miny - 5000.).abs() > 0.05
    {
        return Err(failure(
            "Indiana filename coordinates do not match its published 5000-foot tile bounds",
        ));
    }
    let srs = metadata
        .get("srs")
        .ok_or_else(|| failure("Indiana calibration omitted spatial reference"))?;
    let wkt = srs
        .get("horizontal")
        .and_then(Value::as_str)
        .ok_or_else(|| failure("Indiana tile omitted horizontal CRS"))?;
    let epsg = AUTHORITY
        .captures_iter(wkt)
        .last()
        .and_then(|capture| capture[1].parse().ok())
        .ok_or_else(|| failure("Indiana tile horizontal CRS has no EPSG identity"))?;
    if !srs
        .pointer("/units/horizontal")
        .and_then(Value::as_str)
        .and_then(units)
        .is_some_and(|scale| (scale - 1200. / 3937.).abs() < 1e-12)
    {
        return Err(failure(
            "Indiana tile grid is not declared in US survey feet",
        ));
    }
    Ok(Grid {
        tag: name[1].into(),
        epsg,
        scale: srs
            .pointer("/units/vertical")
            .and_then(Value::as_str)
            .and_then(units),
        datum: srs
            .get("vertical")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}
fn footprint(value: &Value) -> Option<[f64; 4]> {
    geometry_bbox(value).or_else(|| {
        let features = value.get("features")?.as_array()?;
        let mut bounds = None::<[f64; 4]>;
        for feature in features {
            let next = geometry_bbox(feature)?;
            bounds = Some(bounds.map_or(next, |old| {
                [
                    old[0].min(next[0]),
                    old[1].min(next[1]),
                    old[2].max(next[2]),
                    old[3].max(next[3]),
                ]
            }));
        }
        bounds
    })
}
pub(super) fn discover(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let base = source
        .discovery
        .parameters
        .get("bucket_url")
        .and_then(Value::as_str)
        .unwrap_or("https://giselevationingov.s3.amazonaws.com/");
    let index=source.discovery.parameters.get("acquisition_index_url").and_then(Value::as_str).unwrap_or("https://gisdata.in.gov/server/rest/services/Hosted/Indiana3DEPLidarAcquisitionBlockDates/FeatureServer/0");
    let (acquisitions, complete) = indexes::query_features(index, area, session)?;
    let years: HashSet<u16> = acquisitions
        .iter()
        .filter_map(|feature| {
            property(feature, "field4")
                .and_then(Value::as_i64)
                .and_then(year)
        })
        .collect();
    let mut result = Discovery {
        complete,
        ..Default::default()
    };
    let mut seen = HashSet::new();
    let root = "copc/statewide/";
    for year_prefix in list(base, root, true, false, session)? {
        let Some(acquisition_year) = year_prefix
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .and_then(|year| year.parse::<u16>().ok())
        else {
            note(
                &mut result,
                "Indiana bucket has an unrecognized acquisition-year branch",
            );
            continue;
        };
        // The 3DEP acquisition index covers later flights. Preserve the
        // independently published 2011–2013 statewide branches as well.
        if !years.is_empty() && acquisition_year > 2013 && !years.contains(&acquisition_year) {
            continue;
        }
        for zone in list(base, &year_prefix, true, false, session)? {
            for branch in list(base, &zone, true, false, session)? {
                session.context.check()?;
                let Some(sample) = list(base, &branch, false, true, session)?
                    .into_iter()
                    .next()
                else {
                    continue;
                };
                let Some(stem) = sample.strip_suffix(".copc.laz") else {
                    note(
                        &mut result,
                        "Indiana branch first object is not a recognized COPC tile",
                    );
                    continue;
                };
                let metadata_url = join(base, &format!("{stem}.copc.metadata.json"))
                    .ok_or_else(|| failure("Invalid Indiana metadata URL"))?;
                let grid = match session
                    .json(&metadata_url)
                    .and_then(|metadata| calibrate(&sample, &metadata))
                {
                    Ok(grid) => grid,
                    Err(error) if crate::engine::lidar::report::fatal(&error) => return Err(error),
                    Err(error) => {
                        note(
                            &mut result,
                            format!("Indiana branch calibration unavailable: {}", error.detail),
                        );
                        continue;
                    }
                };
                let transform = crate::engine::lidar::remote::crs::Transform::new(grid.epsg)?;
                let mut bounds = [
                    f64::INFINITY,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                    f64::NEG_INFINITY,
                ];
                for step in 0..=16 {
                    let t = step as f64 / 16.;
                    let x = area[0] + (area[2] - area[0]) * t;
                    let y = area[1] + (area[3] - area[1]) * t;
                    for (lon, lat) in [(x, area[1]), (x, area[3]), (area[0], y), (area[2], y)] {
                        let (x, y) = transform.to_source(lon, lat)?;
                        bounds = [
                            bounds[0].min(x),
                            bounds[1].min(y),
                            bounds[2].max(x),
                            bounds[3].max(y),
                        ];
                    }
                }
                let cells = [
                    (bounds[0] / 5000.).floor() as i64,
                    (bounds[1] / 5000.).floor() as i64,
                    (bounds[2] / 5000.).floor() as i64,
                    (bounds[3] / 5000.).floor() as i64,
                ];
                let count = (cells[2] - cells[0] + 1)
                    .checked_mul(cells[3] - cells[1] + 1)
                    .filter(|count| *count > 0 && *count <= 128)
                    .ok_or_else(|| {
                        bounded("Indiana requested area exceeds spatial prefix cell budget")
                    })?;
                let _ = count;
                for x in cells[0]..=cells[2] {
                    for y in cells[1]..=cells[3] {
                        if !(0..=1999).contains(&x) || !(0..=1999).contains(&y) {
                            continue;
                        }
                        let prefix = format!("{branch}{}{:04}{:04}_", grid.tag, x * 5, y * 5);
                        for key in list(base, &prefix, false, false, session)? {
                            let Some(stem) = key.strip_suffix(".copc.laz") else {
                                continue;
                            };
                            if !seen.insert(key.clone()) {
                                continue;
                            }
                            let foot_url = join(base, &format!("{stem}.copc_footprint.geojson"))
                                .ok_or_else(|| failure("Invalid Indiana footprint URL"))?;
                            let tile_bounds = match session.json(&foot_url).and_then(|value| {
                                footprint(&value).ok_or_else(|| {
                                    failure("Indiana tile footprint has no geographic bounds")
                                })
                            }) {
                                Ok(bounds) => bounds,
                                Err(error) if crate::engine::lidar::report::fatal(&error) => {
                                    return Err(error);
                                }
                                Err(error) => {
                                    note(
                                        &mut result,
                                        format!(
                                            "Indiana candidate footprint unavailable: {}",
                                            error.detail
                                        ),
                                    );
                                    continue;
                                }
                            };
                            if !intersects(Some(tile_bounds), area) {
                                continue;
                            }
                            let metadata_url = join(base, &format!("{stem}.copc.metadata.json"))
                                .ok_or_else(|| failure("Invalid Indiana candidate metadata URL"))?;
                            let tile_grid = match session
                                .json(&metadata_url)
                                .and_then(|metadata| calibrate(&key, &metadata))
                            {
                                Ok(tile_grid) if tile_grid.epsg == grid.epsg => tile_grid,
                                Ok(_) => {
                                    note(
                                        &mut result,
                                        "Indiana candidate CRS disagrees with its calibrated grid branch",
                                    );
                                    continue;
                                }
                                Err(error) if crate::engine::lidar::report::fatal(&error) => {
                                    return Err(error);
                                }
                                Err(error) => {
                                    note(
                                        &mut result,
                                        format!(
                                            "Indiana selected tile metadata unavailable: {}",
                                            error.detail
                                        ),
                                    );
                                    continue;
                                }
                            };
                            let mut spec = reference(source);
                            spec.url = join(base, &key)
                                .ok_or_else(|| failure("Invalid Indiana COPC URL"))?;
                            spec.epsg = Some(tile_grid.epsg);
                            spec.vertical_scale_m = tile_grid.scale;
                            spec.vertical_datum = tile_grid.datum;
                            spec.bbox = Some(tile_bounds);
                            result.assets.push(remote(
                                key,
                                branch.clone(),
                                AssetKind::Copc,
                                spec,
                                None,
                                acquisition_year,
                            ));
                            check_assets(&result.assets)?;
                        }
                    }
                }
            }
        }
    }
    Ok(result)
}
