//! ArcGIS feature indexes, exact mosaic locks, S3 and bounded directory inventories.
use super::*;
fn url_query(
    base: &str,
    operation: Option<&str>,
    fields: &[(&str, String)],
) -> SurfaceResult<String> {
    let mut url = reqwest::Url::parse(base).map_err(|_| failure("Invalid provider index URL"))?;
    let path = url
        .path()
        .trim_end_matches('/')
        .trim_end_matches("/query")
        .to_string();
    url.set_path(&match operation {
        Some(operation) => format!("{path}/{operation}"),
        None => path,
    });
    let existing: Vec<_> = url
        .query_pairs()
        .filter(|(key, _)| key != "f")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    url.query_pairs_mut().extend_pairs(existing);
    url.query_pairs_mut().append_pair("f", "json");
    for (key, value) in fields {
        url.query_pairs_mut().append_pair(key, value);
    }
    Ok(url.to_string())
}
fn query_fields(area: [f64; 4]) -> Vec<(&'static str, String)> {
    vec![
        ("where", "1=1".into()),
        (
            "geometry",
            area.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(","),
        ),
        ("geometryType", "esriGeometryEnvelope".into()),
        ("inSR", "4326".into()),
        ("spatialRel", "esriSpatialRelIntersects".into()),
        ("outSR", "4326".into()),
        ("outFields", "*".into()),
        ("returnGeometry", "true".into()),
    ]
}

pub(super) fn known_ground_url(source: &LidarSource) -> Option<&'static str> {
    match source.id.as_str() {
        "il-isgs-ilhmp-dsm" => Some(
            "https://data.isgs.illinois.edu/arcgis/rest/services/Elevation/IL_Statewide_Lidar_DEM_SPE/ImageServer",
        ),
        _ => None,
    }
}
fn provider_error(doc: &Value) -> SurfaceResult<()> {
    if let Some(error) = doc.get("error") {
        let code = error
            .get("code")
            .or_else(|| error.get("status"))
            .and_then(Value::as_i64);
        Err(failure(
            if code.is_some_and(|code| matches!(code, 401 | 403 | 499)) {
                "Provider index requires authentication; no authorized delivery session is configured".to_string()
            } else {
                format!(
                    "Provider index rejected query{}",
                    code.map(|code| format!(" (code {code})"))
                        .unwrap_or_default()
                )
            },
        ))
    } else {
        Ok(())
    }
}
pub(super) fn query_features(
    base: &str,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<(Vec<Value>, bool)> {
    let metadata = session.json(&url_query(base, None, &[])?)?;
    provider_error(&metadata)?;
    let size = metadata
        .get("maxRecordCount")
        .and_then(Value::as_u64)
        .unwrap_or(1000)
        .clamp(1, 1000) as usize;
    let mut fields = query_fields(area);
    if base.contains("/ImageServer")
        && let Some((_, value)) = fields.iter_mut().find(|(key, _)| *key == "where")
    {
        *value = "Category=1".into();
    }
    fields.push(("returnIdsOnly", "true".into()));
    fields.retain(|(key, _)| *key != "outFields" && *key != "returnGeometry");
    let ids = session.json(&url_query(base, Some("query"), &fields)?)?;
    provider_error(&ids)?;
    if let Some(ids) = ids.get("objectIds").and_then(Value::as_array) {
        if ids.len() > MAX_ASSETS {
            return Err(bounded("ArcGIS spatial query exceeds feature budget"));
        }
        let mut ids: Vec<_> = ids.iter().filter_map(text_id).collect();
        ids.sort();
        ids.dedup();
        let mut features = Vec::new();
        let mut complete = true;
        for chunk in ids.chunks(size) {
            let mut fields = query_fields(area);
            if base.contains("/ImageServer")
                && let Some((_, value)) = fields.iter_mut().find(|(key, _)| *key == "where")
            {
                *value = "Category=1".into();
            }
            fields.push(("objectIds", chunk.join(",")));
            let page = session.json(&url_query(base, Some("query"), &fields)?)?;
            provider_error(&page)?;
            if page.get("exceededTransferLimit").and_then(Value::as_bool) == Some(true) {
                complete = false;
            }
            let page_features = page
                .get("features")
                .and_then(Value::as_array)
                .ok_or_else(|| failure("ArcGIS query omitted features"))?;
            features.extend(page_features.iter().cloned());
            if page_features.len() < chunk.len() {
                complete = false
            }
        }
        return Ok((features, complete));
    }
    // Older servers support offsets rather than returnIdsOnly.
    let oid = metadata
        .get("objectIdField")
        .or_else(|| metadata.get("objectIdFieldName"))
        .and_then(Value::as_str);
    let mut features = Vec::new();
    let mut seen = HashSet::new();
    for offset in (0..MAX_ASSETS).step_by(size) {
        let mut fields = query_fields(area);
        fields.push(("resultOffset", offset.to_string()));
        fields.push(("resultRecordCount", size.to_string()));
        if let Some(oid) = oid {
            fields.push(("orderByFields", oid.into()));
        }
        let page = session.json(&url_query(base, Some("query"), &fields)?)?;
        provider_error(&page)?;
        let items = page
            .get("features")
            .and_then(Value::as_array)
            .ok_or_else(|| failure("ArcGIS query omitted features"))?;
        let key = items.first().map(Value::to_string).unwrap_or_default();
        if !items.is_empty() && !seen.insert(key) {
            return Ok((features, false));
        }
        features.extend(items.iter().cloned());
        if features.len() > MAX_ASSETS {
            return Err(bounded("ArcGIS inventory exceeds feature budget"));
        }
        if page.get("exceededTransferLimit").and_then(Value::as_bool) != Some(true)
            && items.len() < size
        {
            return Ok((features, true));
        }
    }
    Ok((features, false))
}
pub(super) fn arcgis(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let mut queue = VecDeque::from([source.discovery.url.clone()]);
    let mut seen = HashSet::new();
    let mut out = Discovery {
        complete: true,
        ..Default::default()
    };
    while let Some(base) = queue.pop_front() {
        if !seen.insert(base.clone()) {
            continue;
        }
        if seen.len() > MAX_PAGES {
            return Err(bounded("ArcGIS layer inventory exceeds budget"));
        }
        let metadata = session.json(&url_query(&base, None, &[])?)?;
        provider_error(&metadata)?;
        if let Some(layers) = metadata.get("layers").and_then(Value::as_array) {
            for layer in layers {
                if layer
                    .get("subLayerIds")
                    .and_then(Value::as_array)
                    .is_some_and(|ids| !ids.is_empty())
                {
                    continue;
                }
                if let Some(id) = layer.get("id").and_then(Value::as_u64) {
                    let mut url = reqwest::Url::parse(&base)
                        .map_err(|_| failure("Invalid ArcGIS service URL"))?;
                    url.set_query(None);
                    url.set_path(&format!("{}/{}", url.path().trim_end_matches('/'), id));
                    queue.push_back(url.to_string());
                }
            }
        } else {
            let (features, complete) = query_features(&base, area, session)?;
            out.complete &= complete;
            for feature in features {
                let bounds = geometry_bbox(&feature);
                if !intersects(bounds, area) {
                    continue;
                }
                let props = feature
                    .get("attributes")
                    .or_else(|| feature.get("properties"))
                    .unwrap_or(&feature);
                if source.product == "dsm"
                    && let Some(pairs) = record_pairs(source, &feature, &base, bounds)?
                {
                    out.assets.extend(pairs);
                    check_assets(&out.assets)?;
                    continue;
                }
                let value = source
                    .discovery
                    .parameters
                    .get("asset_url_field")
                    .and_then(Value::as_str)
                    .and_then(|key| props.get(key))
                    .unwrap_or(props);
                let acquisition = if let Some(fields) = source
                    .discovery
                    .parameters
                    .get("acquisition_fields")
                    .and_then(Value::as_array)
                {
                    let parts: Option<Vec<_>> = fields
                        .iter()
                        .map(|field| {
                            let key = field.as_str()?;
                            let value = props.get(key)?.as_str()?.trim();
                            (!value.is_empty()).then_some(value)
                        })
                        .collect();
                    match parts.filter(|parts| !parts.is_empty()) {
                        Some(parts) => Some(json!(parts).to_string()),
                        None => {
                            note(
                                &mut out,
                                "ArcGIS tile lacks a complete acquisition identity",
                            );
                            continue;
                        }
                    }
                } else {
                    None
                };
                let first = out.assets.len();
                collect_urls(source, value, &base, bounds, &mut out.assets)?;
                if let Some(acquisition) = acquisition {
                    for asset in &mut out.assets[first..] {
                        asset.acquisition_id = acquisition.clone();
                    }
                }
                check_assets(&out.assets)?;
            }
        }
    }
    pair_rasters(source, &mut out);
    header_filter(out, area, session)
}
pub(super) fn direct(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
    kind_override: Option<AssetKind>,
) -> SurfaceResult<Discovery> {
    let surface = reference(source);
    let ground = session
        .ground
        .as_ref()
        .map(reference)
        .or_else(|| known_ground_url(source).map(AssetSpec::new));
    let kind = if let Some(kind) = kind_override {
        kind
    } else if reqwest::Url::parse(&surface.url)
        .is_ok_and(|url| url.path().trim_end_matches('/').ends_with("/ImageServer"))
    {
        AssetKind::ArcGisPair
    } else if source.product == "height_above_ground" {
        AssetKind::HeightRaster
    } else {
        kind(&surface.url, "").ok_or_else(|| failure("Source has no readable numerical asset"))?
    };
    if kind == AssetKind::ArcGisPair {
        let ground = ground.ok_or_else(|| {
            failure("Numerical surface service has no configured matching terrain service")
        })?;
        return mosaic_pairs(source, surface, ground, area, session);
    }
    if matches!(kind, AssetKind::RasterPair | AssetKind::WcsPair) && ground.is_none() {
        return Err(failure(
            "Absolute DSM needs its matching same-survey ground raster",
        ));
    }
    let mut surface = surface;
    surface.bbox = source.coverage.bbox;
    Ok(Discovery {
        assets: vec![remote(
            source.id.clone(),
            source.id.clone(),
            kind,
            surface,
            ground,
            source.quality.acquisition_years.map_or(0, |v| v[1]),
        )],
        complete: true,
        notes: Vec::new(),
    })
}
fn survey_key(feature: &Value) -> Option<String> {
    let p = feature
        .get("attributes")
        .or_else(|| feature.get("properties"))
        .unwrap_or(feature);
    let value = [
        "GroupName",
        "Survey",
        "SurveyName",
        "Project",
        "ProjectName",
        "Acquisition",
        "Name",
    ]
    .iter()
    .find_map(|key| {
        p.get(*key)
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
    })?;
    let mut key = value.to_ascii_lowercase();
    for marker in [
        "digital_surface_model",
        "digital_terrain_model",
        "digital_elevation_model",
        "dsm",
        "dtm",
        "dem",
    ] {
        key = key.replace(marker, "");
    }
    let key = key
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_string();
    (!key.is_empty()).then_some(key)
}
fn raster_id(feature: &Value) -> Option<u64> {
    let p = feature
        .get("attributes")
        .or_else(|| feature.get("properties"))
        .unwrap_or(feature);
    ["OBJECTID", "ObjectID", "objectid", "RasterID", "OID"]
        .iter()
        .find_map(|key| p.get(*key).and_then(Value::as_u64))
}
fn lock(spec: &AssetSpec, ids: &[u64]) -> SurfaceResult<AssetSpec> {
    let mut result = spec.clone();
    let mut url =
        reqwest::Url::parse(&spec.url).map_err(|_| failure("Invalid raster service URL"))?;
    let pairs: Vec<_> = url
        .query_pairs()
        .filter(|(key, _)| key != "mosaicRule")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    url.query_pairs_mut().extend_pairs(pairs).append_pair("mosaicRule",&json!({"mosaicMethod":"esriMosaicLockRaster","lockRasterIds":ids,"mosaicOperation":"MT_FIRST"}).to_string());
    result.url = url.to_string();
    Ok(result)
}
pub(super) fn mosaic_pairs(
    source: &LidarSource,
    surface: AssetSpec,
    ground: AssetSpec,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let (surfaces, s_complete) = query_features(&surface.url, area, session)?;
    let (grounds, g_complete) = query_features(&ground.url, area, session)?;
    let mut output = Discovery {
        complete: s_complete && g_complete,
        ..Default::default()
    };
    let mut groups: HashMap<String, Vec<&Value>> = HashMap::new();
    for feature in &grounds {
        if let Some(key) = survey_key(feature) {
            groups.entry(key).or_default().push(feature)
        }
    }
    let mut surface_groups: HashMap<String, Vec<&Value>> = HashMap::new();
    for feature in &surfaces {
        if let Some(key) = survey_key(feature) {
            surface_groups.entry(key).or_default().push(feature)
        } else {
            note(&mut output, "DSM mosaic record lacks a named acquisition");
        }
    }
    for (key, features) in surface_groups {
        let Some(ground_features) = groups.get(&key) else {
            note(
                &mut output,
                "No same-acquisition ground mosaic records for a DSM",
            );
            continue;
        };
        // Keep each intersecting tile pair as its own footprint. A union
        // envelope would incorrectly turn gaps between disjoint records into
        // covered catalog area.
        let mut comparisons = 0usize;
        for surface_record in &features {
            for ground_record in ground_features {
                session.context.check()?;
                comparisons = comparisons.saturating_add(1);
                if comparisons > MAX_ASSETS.saturating_mul(8) {
                    return Err(bounded("Mosaic acquisition intersection budget exceeded"));
                }
                let surface_bounds = geometry_bbox(surface_record);
                let ground_bounds = geometry_bbox(ground_record);
                let bounds = if let (Some(s), Some(g)) = (surface_bounds, ground_bounds) {
                    let Some(bounds) = valid_bounds([
                        s[0].max(g[0]),
                        s[1].max(g[1]),
                        s[2].min(g[2]),
                        s[3].min(g[3]),
                    ]) else {
                        continue;
                    };
                    Some(bounds)
                } else {
                    None
                };
                let (Some(surface_id), Some(ground_id)) =
                    (raster_id(surface_record), raster_id(ground_record))
                else {
                    note(
                        &mut output,
                        "Mosaic acquisition lacks stable raster object IDs",
                    );
                    continue;
                };
                let mut s = lock(&surface, &[surface_id])?;
                let mut g = lock(&ground, &[ground_id])?;
                s.bbox = bounds;
                g.bbox = bounds;
                output.assets.push(remote(
                    format!("{}/{key}/{surface_id}/{ground_id}", source.id),
                    key.clone(),
                    AssetKind::ArcGisPair,
                    s,
                    Some(g),
                    source.quality.acquisition_years.map_or(0, |v| v[1]),
                ));
                check_assets(&output.assets)?;
            }
        }
    }
    Ok(output)
}

fn excluded_name(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "hillshade",
        "thumbnail",
        "metadata",
        "tileindex",
        "tile_index",
        "footprint",
        "breakline",
        "contour",
        "intensity",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

fn composite_asset(
    source: &LidarSource,
    record: &Value,
    base: &str,
    bounds: Option<[f64; 4]>,
) -> SurfaceResult<Option<RemoteAsset>> {
    let (Some(path), Some(tile), Some(extension)) = (
        record.get("PATH").and_then(Value::as_str),
        record.get("TILE").and_then(Value::as_str),
        record.get("EXT").and_then(Value::as_str),
    ) else {
        return Ok(None);
    };
    if tile.is_empty()
        || !tile
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        || !extension.starts_with('.')
        || extension.len() > 8
    {
        return Err(failure("State tile-index filename fields are invalid"));
    }
    let label = format!(
        "{path} {}",
        record
            .get("TILE_INDEX")
            .and_then(Value::as_str)
            .unwrap_or("")
    )
    .to_ascii_lowercase();
    let ground = ["dtm", "dem", "dtms", "dems", "bareearth", "bare_earth"]
        .iter()
        .any(|word| {
            label
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .any(|value| value == *word)
                || label.contains(&format!("/{word}/"))
        });
    let surface = ["dsm", "dsms", "dsmfr", "firstreturn", "first_return"]
        .iter()
        .any(|word| label.contains(word));
    if (surface || ground)
        && !matches!(
            extension.to_ascii_lowercase().as_str(),
            ".zip" | ".tif" | ".tiff"
        )
    {
        return Err(failure(
            "State DSM/DTM tile uses an unsupported numerical raster codec",
        ));
    }
    let directory = join(base, &format!("{}/", path.trim_end_matches('/')))
        .ok_or_else(|| failure("Invalid state point/raster tile directory"))?;
    let filename = if tile
        .to_ascii_lowercase()
        .ends_with(&extension.to_ascii_lowercase())
    {
        tile.to_string()
    } else {
        format!("{tile}{extension}")
    };
    let url =
        join(&directory, &filename).ok_or_else(|| failure("Invalid state tile download URL"))?;
    let kind = if surface || ground {
        AssetKind::RasterPair
    } else {
        let Some(kind) = kind(&url, "") else {
            return Ok(None);
        };
        kind
    };
    if !wanted(source, kind) {
        return Ok(None);
    }
    let mut spec = reference(source);
    spec.url = url;
    spec.bbox = bounds;
    let acquisition = record
        .get("TILE_INDEX")
        .and_then(Value::as_str)
        .unwrap_or(&source.id)
        .to_string();
    Ok(Some(remote(
        format!("{acquisition}/{tile}"),
        acquisition.clone(),
        kind,
        spec,
        None,
        providers::project_year(&acquisition),
    )))
}

/// Several state indexes (including Utah) advertise DSM and DTM URLs as
/// separate fields on the same acquisition feature. Preserve that explicit
/// relationship even when UUID file names carry no product token.
fn record_pairs(
    source: &LidarSource,
    record: &Value,
    base: &str,
    bounds: Option<[f64; 4]>,
) -> SurfaceResult<Option<Vec<RemoteAsset>>> {
    let props = record
        .get("attributes")
        .or_else(|| record.get("properties"))
        .unwrap_or(record);
    let Some(map) = props.as_object() else {
        return Ok(None);
    };
    let mut surfaces = Vec::new();
    let mut grounds = Vec::new();
    for (key, value) in map {
        let key = key.to_ascii_lowercase();
        if excluded_name(&key) {
            continue;
        }
        let Some(href) = value.as_str().and_then(|href| join(base, href)) else {
            continue;
        };
        if !matches!(
            kind(&href, ""),
            Some(AssetKind::RasterPair | AssetKind::Las)
        ) {
            continue;
        }
        let role = if key.contains("dsm") || key.contains("surface") {
            Some(false)
        } else if key.contains("dtm") || key.contains("dem") || key.contains("ground") {
            Some(true)
        } else {
            None
        };
        if let Some(ground) = role {
            let mut spec = reference(source);
            spec.url = href;
            spec.bbox = bounds;
            if ground {
                grounds.push(spec)
            } else {
                surfaces.push(spec)
            }
        }
    }
    if surfaces.is_empty() || grounds.is_empty() {
        return Ok(None);
    }
    if surfaces.len() != 1 || grounds.len() != 1 {
        return Err(failure(
            "State acquisition feature advertises ambiguous DSM/DTM asset fields",
        ));
    }
    let id = [
        "survey_id",
        "project_id",
        "ProjectName",
        "Name",
        "OBJECTID",
        "id",
    ]
    .iter()
    .find_map(|key| props.get(*key).and_then(text_id))
    .unwrap_or_else(|| surfaces[0].url.clone());
    let year = ["Year", "year", "AcquisitionYear"]
        .iter()
        .find_map(|key| props.get(*key).and_then(Value::as_u64))
        .and_then(|year| u16::try_from(year).ok())
        .unwrap_or(0);
    Ok(Some(vec![remote(
        format!("{}/{id}", source.id),
        id,
        AssetKind::RasterPair,
        surfaces.remove(0),
        Some(grounds.remove(0)),
        year,
    )]))
}
pub(super) fn collect_urls(
    source: &LidarSource,
    value: &Value,
    base: &str,
    bounds: Option<[f64; 4]>,
    out: &mut Vec<RemoteAsset>,
) -> SurfaceResult<()> {
    fn visit(
        source: &LidarSource,
        value: &Value,
        base: &str,
        bounds: Option<[f64; 4]>,
        out: &mut Vec<RemoteAsset>,
        depth: usize,
    ) -> SurfaceResult<()> {
        if depth > 32 {
            return Err(failure("Provider inventory nesting exceeds budget"));
        }
        match value {
            Value::String(text) => {
                if text.contains('<') {
                    static EMBEDDED_LINKS: std::sync::LazyLock<regex::Regex> =
                        std::sync::LazyLock::new(|| {
                            regex::Regex::new(r#"(?i)href\s*=\s*["']([^"']+)["']"#)
                                .expect("constant embedded HTML link pattern")
                        });
                    for capture in EMBEDDED_LINKS.captures_iter(text) {
                        if let Some(url) = join(base, &xml_unescape(&capture[1])) {
                            visit(source, &Value::String(url), base, bounds, out, depth + 1)?;
                        }
                    }
                    return Ok(());
                }
                let url = if text.starts_with("https://")
                    || text.starts_with("http://")
                    || (!text.contains(char::is_whitespace)
                        && (text.contains('/')
                            || [".las", ".laz", ".tif", ".tiff", ".zip", "ept.json"]
                                .iter()
                                .any(|suffix| text.to_ascii_lowercase().ends_with(suffix))))
                {
                    join(base, text)
                } else {
                    None
                };
                if let Some(url) = url
                    && let Some(k) = kind(&url, "")
                    && wanted(source, k)
                    && !excluded_name(&url)
                {
                    let mut spec = reference(source);
                    spec.url = url.clone();
                    spec.bbox = bounds;
                    out.push(remote(url.clone(), source.id.clone(), k, spec, None, 0));
                    check_assets(out)?;
                }
            }
            Value::Object(map) => {
                let b = geometry_bbox(value).or(bounds);
                if source.product == "dsm"
                    && let Some(pairs) = record_pairs(source, value, base, b)?
                {
                    out.extend(pairs);
                    check_assets(out)?;
                    return Ok(());
                }
                if let Some(asset) = composite_asset(source, value, base, b)? {
                    out.push(asset);
                    check_assets(out)?;
                    return Ok(());
                }
                for (key, child) in map {
                    if matches!(
                        key.to_ascii_lowercase().as_str(),
                        "name"
                            | "title"
                            | "description"
                            | "filename"
                            | "displayname"
                            | "thumbnail"
                            | "metadata"
                    ) {
                        continue;
                    }
                    visit(source, child, base, b, out, depth + 1)?;
                }
            }
            Value::Array(values) => {
                for child in values {
                    visit(source, child, base, bounds, out, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    visit(source, value, base, bounds, out, 0)
}
pub(super) fn pair_rasters(source: &LidarSource, found: &mut Discovery) {
    if source.product == "point_cloud" {
        return;
    }
    static PRODUCT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)(^|[/_.-])(dsmfr|dsms|dsm|dtms|dtm|dems|demhf|demhe|hfdem|dem|first_return|firstreturn|bare_earth|bareearth)([/_.-]|$)")
            .expect("constant product pattern")
    });
    let key = |url: &str| {
        PRODUCT
            .replace_all(url, "${1}product${3}")
            .to_ascii_lowercase()
    };
    let is_ground = |url: &str| {
        let words: Vec<_> = url.split(|c: char| !c.is_ascii_alphanumeric()).collect();
        words.iter().any(|word| {
            [
                "dtm",
                "dtms",
                "dem",
                "dems",
                "demhf",
                "demhe",
                "hfdem",
                "bareearth",
            ]
            .iter()
            .any(|ground| word.eq_ignore_ascii_case(ground))
        }) || url.to_ascii_lowercase().contains("bare_earth")
    };
    let mut grounds: HashMap<String, Vec<AssetSpec>> = HashMap::new();
    for asset in &found.assets {
        if asset.kind == AssetKind::RasterPair && is_ground(&asset.surface.url) {
            grounds
                .entry(key(&asset.surface.url))
                .or_default()
                .push(asset.surface.clone());
        }
    }
    found.assets.retain(|asset| !is_ground(&asset.surface.url));
    for asset in &mut found.assets {
        if asset.kind == AssetKind::RasterPair && asset.ground.is_none() {
            if source.product == "height_above_ground" {
                asset.kind = AssetKind::HeightRaster
            } else if let Some(candidates) = grounds.get(&key(&asset.surface.url))
                && candidates.len() == 1
            {
                asset.ground = Some(candidates[0].clone());
            }
        }
    }
}
pub(super) fn inventory(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let root = reqwest::Url::parse(&source.discovery.url)
        .map_err(|_| failure("Invalid provider inventory URL"))?;
    let root_scope = if root.path().ends_with('/') {
        root.path().to_string()
    } else {
        root.path()
            .rsplit_once('/')
            .map(|(directory, _)| format!("{directory}/"))
            .unwrap_or_else(|| "/".into())
    };
    let mut queue = VecDeque::from([root.to_string()]);
    let mut seen = HashSet::new();
    let mut result = Discovery {
        complete: true,
        ..Default::default()
    };
    static LINKS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?i)href\s*=\s*["']([^"']+)["']"#).expect("constant HTML link pattern")
    });
    while let Some(url) = queue.pop_front() {
        if !seen.insert(url.clone()) {
            continue;
        }
        if queue.len() > MAX_ASSETS {
            return Err(bounded("Provider directory queue exceeds budget"));
        }
        let text = session.text(&url)?;
        if let Ok(doc) = serde_json::from_str::<Value>(&text) {
            provider_error(&doc)?;
            collect_urls(source, &doc, &url, geometry_bbox(&doc), &mut result.assets)?;
            let next_pages = next_links(&doc);
            let declared = doc
                .get("count")
                .or_else(|| doc.get("total"))
                .or_else(|| doc.get("numberMatched"))
                .and_then(Value::as_u64);
            let returned = doc
                .get("results")
                .or_else(|| doc.get("features"))
                .or_else(|| doc.get("items"))
                .and_then(Value::as_array)
                .map(Vec::len);
            if next_pages.is_empty()
                && declared
                    .zip(returned)
                    .is_some_and(|(total, returned)| total > returned as u64)
            {
                note(
                    &mut result,
                    "Provider JSON response advertises more records without a usable continuation link",
                );
            }
            for next in next_pages {
                if let Some(next) = join(&url, &next) {
                    if seen.contains(&next) {
                        note(&mut result, "Provider JSON pagination formed a cycle")
                    } else {
                        queue.push_back(next)
                    }
                }
            }
        } else if text.contains("<ListBucketResult") {
            return s3(source, area, session);
        } else {
            let mut has_directory = false;
            for capture in LINKS.captures_iter(&text) {
                let href = xml_unescape(&capture[1]);
                let Some(next) = join(&url, &href) else {
                    continue;
                };
                if kind(&next, "").is_some() {
                    collect_urls(source, &Value::String(next), &url, None, &mut result.assets)?;
                    continue;
                }
                let Ok(parsed) = reqwest::Url::parse(&next) else {
                    continue;
                };
                if parsed.origin() == root.origin()
                    && parsed.path().starts_with(&root_scope)
                    && (parsed.path().ends_with('/')
                        || parsed.path().ends_with(".html")
                        || parsed.path().ends_with(".htm"))
                    && !parsed.path().ends_with("/../")
                    && parsed.path().len() > root_scope.len()
                    && !seen.contains(&next)
                {
                    has_directory = true;
                    queue.push_back(next);
                }
            }
            if result.assets.is_empty() && !has_directory {
                note(
                    &mut result,
                    "Portal has no downloadable numerical assets or machine-readable delivery route; provider API or credentials are required",
                );
            }
        }
        check_assets(&result.assets)?;
    }
    pair_rasters(source, &mut result);
    header_filter(result, area, session)
}
fn next_links(doc: &Value) -> Vec<String> {
    let mut next = Vec::new();
    if let Some(url) = doc.get("next").and_then(Value::as_str) {
        next.push(url.into())
    }
    if let Some(url) = doc.pointer("/links/next").and_then(Value::as_str) {
        next.push(url.into())
    }
    if let Some(links) = doc.get("links").and_then(Value::as_array) {
        for link in links {
            if link.get("rel").and_then(Value::as_str) == Some("next")
                && let Some(href) = link.get("href").and_then(Value::as_str)
            {
                next.push(href.into())
            }
        }
    }
    next
}
pub(super) fn portal_item(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let mut source = source.clone();
    let mut url = reqwest::Url::parse(&source.discovery.url)
        .map_err(|_| failure("Invalid ArcGIS portal item URL"))?;
    let path = url.path().trim_end_matches("/data").to_string();
    url.set_path(&path);
    url.set_query(Some("f=json"));
    let metadata = session.json(url.as_str())?;
    provider_error(&metadata)?;
    if let Some(service) = metadata
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.trim().is_empty())
    {
        source.discovery.url = service.into();
        return if service.contains("/ImageServer") {
            direct(&source, area, session, None)
        } else if service.contains("/FeatureServer") || service.contains("/MapServer") {
            arcgis(&source, area, session)
        } else {
            inventory(&source, area, session)
        };
    }
    source.discovery.url = format!(
        "{}?f=json",
        join(url.as_str(), &format!("{path}/data"))
            .ok_or_else(|| failure("Invalid portal item data URL"))?
    );
    inventory(&source, area, session)
}

fn xml_unescape(text: &str) -> String {
    let mut out = String::new();
    let mut remaining = text;
    while let Some(index) = remaining.find('&') {
        out.push_str(&remaining[..index]);
        remaining = &remaining[index..];
        let Some(end) = remaining.find(';') else {
            out.push_str(remaining);
            return out;
        };
        let entity = &remaining[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .and_then(|n| u32::from_str_radix(n, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|n| n.parse().ok()))
                .and_then(char::from_u32),
        };
        if let Some(decoded) = decoded {
            out.push(decoded)
        } else {
            out.push_str(&remaining[..=end])
        }
        remaining = &remaining[end + 1..];
    }
    out.push_str(remaining);
    out
}
pub(super) fn tag(text: &str, key: &str) -> Option<String> {
    Some(xml_unescape(
        text.split_once(&format!("<{key}>"))?
            .1
            .split_once(&format!("</{key}>"))?
            .0,
    ))
}
fn s3_location(source: &LidarSource) -> SurfaceResult<(reqwest::Url, String)> {
    if source
        .discovery
        .parameters
        .get("request_payer")
        .and_then(Value::as_str)
        == Some("requester")
    {
        return Err(failure(
            "This S3 source is Requester Pays; authenticated AWS signing and billing credentials are not configured",
        ));
    }
    let p = &source.discovery.parameters;
    let mut url = if let (Some(endpoint), Some(bucket)) = (
        p.get("endpoint_url")
            .or_else(|| p.get("s3_endpoint"))
            .and_then(Value::as_str),
        p.get("bucket").and_then(Value::as_str),
    ) {
        reqwest::Url::parse(&format!("{}/{}", endpoint.trim_end_matches('/'), bucket))
            .map_err(|_| failure("Invalid S3-compatible endpoint"))?
    } else {
        reqwest::Url::parse(&source.discovery.url)
            .map_err(|_| failure("Invalid S3 inventory URL"))?
    };
    let query_prefix = url
        .query_pairs()
        .find(|(key, _)| key == "prefix")
        .map(|(_, value)| value.into_owned());
    let mut prefix = p
        .get("prefix")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or(query_prefix)
        .unwrap_or_default();
    let host = url.host_str().unwrap_or("");
    if host.ends_with(".amazonaws.com")
        && (host.contains(".s3.") || host.contains(".s3-") || host.ends_with(".s3.amazonaws.com"))
    {
        if prefix.is_empty() {
            prefix = url
                .path()
                .trim_start_matches('/')
                .trim_end_matches("index.html")
                .to_string();
        }
        url.set_path("/");
    } else if url.path().ends_with("/index.html") {
        url.set_path(
            url.path()
                .trim_end_matches("/index.html")
                .to_owned()
                .as_str(),
        );
    }
    url.set_query(None);
    Ok((url, prefix))
}
pub(super) fn s3(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let (base, prefix) = s3_location(source)?;
    let mut continuation = None::<String>;
    let mut seen = HashSet::new();
    let mut out = Discovery {
        complete: false,
        ..Default::default()
    };
    loop {
        let mut url = base.clone();
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("list-type", "2")
                .append_pair("max-keys", "1000")
                .append_pair("prefix", &prefix);
            if let Some(token) = &continuation {
                q.append_pair("continuation-token", token);
            }
        }
        let page = session.text(url.as_str())?;
        if !page.contains("<ListBucketResult") {
            return Err(failure(
                "S3 endpoint did not return a ListObjectsV2 inventory",
            ));
        }
        for entry in page.split("<Contents>").skip(1) {
            if let Some(key) = tag(entry, "Key") {
                let mut target = base.clone();
                {
                    let mut segments = target
                        .path_segments_mut()
                        .map_err(|_| failure("Invalid S3 bucket path"))?;
                    segments.pop_if_empty();
                    for part in key.split('/') {
                        segments.push(part);
                    }
                }
                collect_urls(
                    source,
                    &Value::String(target.to_string()),
                    base.as_str(),
                    None,
                    &mut out.assets,
                )?;
            }
        }
        check_assets(&out.assets)?;
        match tag(&page, "IsTruncated").as_deref() {
            Some("false") => {
                out.complete = true;
                break;
            }
            Some("true") => {}
            _ => return Err(failure("S3 inventory omitted IsTruncated completeness")),
        }
        let token = tag(&page, "NextContinuationToken")
            .ok_or_else(|| failure("Truncated S3 inventory omitted continuation token"))?;
        if !seen.insert(token.clone()) {
            return Err(failure("S3 continuation token formed a cycle"));
        }
        continuation = Some(token);
    }
    pair_rasters(source, &mut out);
    header_filter(out, area, session)
}
