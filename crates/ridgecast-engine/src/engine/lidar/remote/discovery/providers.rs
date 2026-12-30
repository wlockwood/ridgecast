//! Provider-specific delivery bindings, separate from generic protocol readers.
use super::*;

fn polygon(area: [f64; 4]) -> String {
    json!({"type":"Polygon","coordinates":[[[area[0],area[1]],[area[2],area[1]],[area[2],area[3]],[area[0],area[3]],[area[0],area[1]]]]}).to_string()
}
pub(super) fn project_year(name: &str) -> u16 {
    static YEAR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:^|[^0-9])((?:19|20)\d{2})(?:[^0-9]|$)")
            .expect("constant year pattern")
    });
    YEAR.captures_iter(name)
        .filter_map(|c| c[1].parse().ok())
        .max()
        .unwrap_or(0)
}
fn product_name(name: &str) -> Option<&'static str> {
    let name = name.trim().to_ascii_lowercase();
    if [
        "hillshade",
        "metadata",
        "intensity",
        "contour",
        "boundary",
        "hs",
        "ortho",
    ]
    .iter()
    .any(|word| {
        name.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|token| token == *word)
    }) {
        return None;
    }
    if name.contains("point cloud")
        || matches!(
            name.as_str(),
            "las" | "laz" | "lidar pointcloud" | "pointcloud"
        )
    {
        Some("point")
    } else if name == "dsm" || name.starts_with("dsm ") {
        Some("surface")
    } else if name == "dtm" || name == "dem" || name.starts_with("dtm ") {
        Some("ground")
    } else {
        None
    }
}
pub(super) fn project_portal(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
    alaska: bool,
) -> SurfaceResult<Discovery> {
    let base = if alaska {
        "https://elevation.alaska.gov/"
    } else {
        "https://lidarportal.dnr.wa.gov/"
    };
    let catalog_url = source
        .discovery
        .parameters
        .get("project_catalog_endpoint")
        .and_then(Value::as_str)
        .unwrap_or(&source.discovery.url);
    let catalog = session.json(catalog_url)?;
    let catalog = catalog
        .as_array()
        .ok_or_else(|| failure("Project portal catalog omitted project array"))?;
    let mut project_bounds: HashMap<String, Option<[f64; 4]>> = HashMap::new();
    for project in catalog {
        let Some(name) = project.get("name").and_then(Value::as_str) else {
            continue;
        };
        let b = project
            .get("datasets")
            .and_then(Value::as_array)
            .and_then(|datasets| datasets.iter().find_map(geometry_bbox));
        project_bounds.insert(name.into(), b);
    }
    let encoded = polygon(area);
    let endpoint = source
        .discovery
        .parameters
        .get("aoi_query_endpoint")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{base}{}", if alaska { "query.json" } else { "query" }));
    let doc = session.post_form(&endpoint, &[("geojson".into(), encoded.clone())])?;
    let rows = doc
        .as_array()
        .ok_or_else(|| failure("Project portal spatial query omitted dataset rows"))?;
    let mut groups: HashMap<String, Vec<&Value>> = HashMap::new();
    for row in rows {
        if row.get("files").and_then(Value::as_u64) == Some(0) {
            continue;
        }
        let Some(name) = row.get("project_name").and_then(Value::as_str) else {
            continue;
        };
        if intersects(project_bounds.get(name).copied().flatten(), area) {
            groups.entry(name.into()).or_default().push(row);
        }
    }
    let mut result = Discovery {
        complete: true,
        ..Default::default()
    };
    for (project, rows) in groups {
        let points: Vec<_> = rows
            .iter()
            .filter(|row| {
                row.get("dataset_name")
                    .and_then(Value::as_str)
                    .and_then(product_name)
                    == Some("point")
            })
            .collect();
        let surfaces: Vec<_> = rows
            .iter()
            .filter(|row| {
                row.get("dataset_name")
                    .and_then(Value::as_str)
                    .and_then(product_name)
                    == Some("surface")
            })
            .collect();
        let grounds: Vec<_> = rows
            .iter()
            .filter(|row| {
                row.get("dataset_name")
                    .and_then(Value::as_str)
                    .and_then(product_name)
                    == Some("ground")
            })
            .collect();
        let make = |row: &Value| -> SurfaceResult<AssetSpec> {
            let id = row
                .get("dataset_id")
                .and_then(text_id)
                .ok_or_else(|| failure("Project dataset omitted identifier"))?;
            let mut url = reqwest::Url::parse(&format!("{base}download"))
                .map_err(|_| failure("Invalid project download URL"))?;
            url.query_pairs_mut()
                .append_pair("ids", &id)
                .append_pair("geojson", &encoded);
            let mut spec = reference(source);
            spec.url = url.to_string();
            spec.bbox = project_bounds.get(&project).copied().flatten();
            Ok(spec)
        };
        if source.product == "point_cloud" || source.product == "mixed" {
            for point in points {
                let id = point
                    .get("dataset_id")
                    .and_then(text_id)
                    .unwrap_or_default();
                result.assets.push(remote(
                    format!("{}/{}", source.id, id),
                    project.clone(),
                    AssetKind::Las,
                    make(point)?,
                    None,
                    project_year(&project),
                ));
            }
        }
        if source.product == "dsm" || source.product == "mixed" {
            if grounds.len() != 1 {
                if !surfaces.is_empty() {
                    note(
                        &mut result,
                        format!("{project}: numerical DSM lacks one matching terrain dataset"),
                    )
                }
                continue;
            }
            for surface in surfaces {
                let id = surface
                    .get("dataset_id")
                    .and_then(text_id)
                    .unwrap_or_default();
                result.assets.push(remote(
                    format!("{}/{}", source.id, id),
                    project.clone(),
                    AssetKind::RasterPair,
                    make(surface)?,
                    Some(make(grounds[0])?),
                    project_year(&project),
                ));
            }
        }
        check_assets(&result.assets)?;
    }
    Ok(result)
}

pub(super) fn noaa_mission(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    static MISSION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"/laz/[^/]+/(\d+)(?:/|$)").expect("constant NOAA mission pattern")
    });
    let id = MISSION
        .captures(&source.discovery.url)
        .and_then(|capture| capture.get(1))
        .ok_or_else(|| failure("NOAA mission identifier missing"))?
        .as_str();
    let item_url = format!(
        "https://noaa-nos-coastal-lidar-pds.s3.amazonaws.com/entwine/stac/DigitalCoast_mission_{id}.json"
    );
    match session.json(&item_url) {
        Ok(item) => {
            let assets = stac::feature_assets(source, &item, &item_url);
            if !assets.is_empty() {
                let mut notes = Vec::new();
                if assets
                    .iter()
                    .any(|asset| !asset.surface.url.contains("noaa-nos-coastal-lidar-pds"))
                {
                    notes.push("NOAA's mission catalog references another delivery host; the unsigned asset URL records the actual host".into());
                }
                return header_filter(
                    Discovery {
                        assets,
                        complete: true,
                        notes,
                    },
                    area,
                    session,
                );
            }
        }
        Err(error) if crate::engine::lidar::report::fatal(&error) => return Err(error),
        Err(_) => {}
    }
    let mut next = source.clone();
    next.discovery.r#type = "static_stac".into();
    next.discovery.url = format!(
        "{}/stac/collection.json",
        source
            .discovery
            .url
            .trim_end_matches("index.html")
            .trim_end_matches('/')
    );
    match stac::discover(&next, area, session) {
        Ok(result) if !result.assets.is_empty() => return Ok(result),
        Err(error) if crate::engine::lidar::report::fatal(&error) => return Err(error),
        _ => {}
    }
    // NOAA's bulk page can have COPC assets even when the EPT conversion is absent.
    indexes::inventory(source, area, session)
}

pub(super) fn colorado(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let datasets = session.json(&source.discovery.url)?;
    let records = datasets
        .as_object()
        .ok_or_else(|| failure("Colorado inventory omitted UUID-keyed datasets"))?;
    let base = reqwest::Url::parse(&source.discovery.url)
        .map_err(|_| failure("Invalid Colorado API URL"))?;
    let formats_url = join(base.as_str(), "/api/lidar/formats")
        .ok_or_else(|| failure("Invalid Colorado format URL"))?;
    let formats = session.json(&formats_url)?;
    let formats = formats
        .as_object()
        .ok_or_else(|| failure("Colorado API omitted format catalog"))?;
    let las: HashSet<_> = formats
        .iter()
        .filter(|(_, value)| {
            value
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| {
                    matches!(name.to_ascii_lowercase().as_str(), "las" | "laz" | "copc")
                })
        })
        .map(|(key, _)| key.as_str())
        .collect();
    let mut found = Discovery {
        complete: true,
        ..Default::default()
    };
    for (id, dataset) in records {
        session.context.check()?;
        let bounds = geometry_bbox(dataset);
        if !intersects(bounds, area) {
            continue;
        }
        if bounds.is_none() {
            note(
                &mut found,
                "Colorado dataset has no geographic footprint; conservatively querying its tile inventory",
            );
        }
        let url = join(base.as_str(), "/api/lidar/tileSummaries")
            .ok_or_else(|| failure("Invalid Colorado tile API URL"))?;
        let data = session.post_json(&url, &json!([id]))?;
        let tiles = data
            .get(id)
            .and_then(Value::as_object)
            .or_else(|| data.as_object())
            .ok_or_else(|| failure("Colorado tile API omitted tile dictionary"))?;
        for (tile_id, tile) in tiles {
            let bounds = geometry_bbox(tile);
            if !intersects(bounds, area) {
                continue;
            }
            let Some(files) = tile
                .pointer("/model/fileSummaries")
                .and_then(Value::as_array)
            else {
                continue;
            };
            for file in files {
                let Some(format) = file
                    .get("format")
                    .and_then(Value::as_str)
                    .filter(|format| las.contains(*format))
                else {
                    continue;
                };
                let mut spec = reference(source);
                spec.url = join(
                    base.as_str(),
                    &format!("/api/lidar/files/{tile_id}/{format}"),
                )
                .ok_or_else(|| failure("Invalid Colorado point-file URL"))?;
                spec.bbox = bounds;
                found.assets.push(remote(
                    format!("{id}/{tile_id}/{format}"),
                    id.clone(),
                    AssetKind::Las,
                    spec,
                    None,
                    dataset
                        .pointer("/model/title")
                        .and_then(Value::as_str)
                        .map(project_year)
                        .unwrap_or(0),
                ));
            }
            check_assets(&found.assets)?;
        }
    }
    Ok(found)
}

pub(super) fn neon(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let product = session.json(&source.discovery.url)?;
    let sites = product
        .pointer("/data/siteCodes")
        .and_then(Value::as_array)
        .ok_or_else(|| failure("NEON product omitted siteCodes"))?;
    let specific = source
        .discovery
        .parameters
        .get("site_code")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            source
                .discovery
                .parameters
                .get("research_scope_id")
                .and_then(Value::as_str)
                .and_then(|scope| scope.rsplit('-').next())
                .map(str::to_ascii_uppercase)
        });
    let mut result = Discovery {
        complete: true,
        ..Default::default()
    };
    for site in sites {
        let Some(code) = site.get("siteCode").and_then(Value::as_str) else {
            continue;
        };
        if specific.as_deref().is_some_and(|selected| selected != code) {
            continue;
        }
        let metadata =
            session.json(&format!("https://data.neonscience.org/api/v0/sites/{code}"))?;
        let p = metadata.get("data").unwrap_or(&metadata);
        // NEON AOP flight boxes can extend well beyond the tower coordinate.
        // Only use the explicit site geometry to exclude a site, never an invented radius.
        if !intersects(geometry_bbox(p), area) {
            continue;
        }
        let urls = site
            .get("availableDataUrls")
            .and_then(Value::as_array)
            .ok_or_else(|| failure("NEON site omitted monthly data URLs"))?;
        for url in urls.iter().filter_map(Value::as_str) {
            let month_id = url_month(url);
            let acquisition = format!("{code}/{month_id}");
            let acquisition_year = month_id
                .get(..4)
                .and_then(|year| year.parse().ok())
                .unwrap_or(0);
            let data = session.json(url)?;
            let files = data
                .pointer("/data/files")
                .and_then(Value::as_array)
                .ok_or_else(|| failure("NEON data endpoint omitted files or denied access"))?;
            let mut month = Discovery {
                complete: true,
                ..Default::default()
            };
            for file in files {
                let Some(url) = file
                    .get("url")
                    .or_else(|| file.get("downloadUrl"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                let name = file.get("name").and_then(Value::as_str).unwrap_or(url);
                let mut spec = reference(source);
                spec.url = url.into();
                spec.bbox = geometry_bbox(file);
                let Some(mut k) = kind(url, name) else {
                    continue;
                };
                if k == AssetKind::Las && source.product == "dsm" {
                    continue;
                }
                if source.product == "point_cloud"
                    && !matches!(k, AssetKind::Las | AssetKind::Copc | AssetKind::Ept)
                {
                    continue;
                }
                if source.product == "height_above_ground" {
                    k = AssetKind::HeightRaster
                }
                month.assets.push(remote(
                    name.into(),
                    acquisition.clone(),
                    k,
                    spec,
                    None,
                    acquisition_year,
                ));
            }
            indexes::pair_rasters(source, &mut month);
            let mut month = header_filter(month, area, session)?;
            result.assets.append(&mut month.assets);
            result.complete &= month.complete;
            result.notes.append(&mut month.notes);
            check_assets(&result.assets)?;
        }
    }
    Ok(result)
}
fn url_month(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| {
            url.path_segments().and_then(|mut segments| {
                segments
                    .find(|part| part.len() == 7 && part.as_bytes().get(4) == Some(&b'-'))
                    .map(str::to_owned)
            })
        })
        .unwrap_or_default()
}

pub(super) fn texas(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    // Official DataHub frontend uses this WFS query to identify intersecting
    // resource area UUIDs; the REST resources endpoint itself has no bbox filter.
    let spatial = source
        .discovery
        .parameters
        .get("spatial_index_url")
        .and_then(Value::as_str)
        .unwrap_or("https://mapserver.tnris.org/");
    let mut url =
        reqwest::Url::parse(spatial).map_err(|_| failure("Invalid Texas spatial-index URL"))?;
    url.query_pairs_mut()
        .append_pair("map", "/tnris_mapfiles/download_areas.map")
        .append_pair("SERVICE", "WFS")
        .append_pair("VERSION", "2.0.0")
        .append_pair("REQUEST", "GetFeature")
        .append_pair("TYPENAMES", "envelope_query")
        .append_pair("outputformat", "geojson")
        .append_pair("SRSNAME", "EPSG:4326")
        .append_pair("xmin", &area[0].to_string())
        .append_pair("ymin", &area[1].to_string())
        .append_pair("xmax", &area[2].to_string())
        .append_pair("ymax", &area[3].to_string());
    let index = session.json(url.as_str())?;
    let features = index
        .get("features")
        .and_then(Value::as_array)
        .ok_or_else(|| failure("Texas spatial index omitted features"))?;
    let mut result = Discovery {
        complete: true,
        ..Default::default()
    };
    let mut seen = HashSet::new();
    for feature in features {
        let bounds = geometry_bbox(feature);
        if !intersects(bounds, area) {
            continue;
        }
        let Some(id) = property(feature, "area_type_id").and_then(Value::as_str) else {
            continue;
        };
        if !seen.insert(id) {
            continue;
        }
        let collections = property(feature, "download")
            .and_then(Value::as_str)
            .unwrap_or("")
            .split(',')
            .filter(|id| !id.is_empty())
            .collect::<HashSet<_>>();
        let mut url = reqwest::Url::parse(&source.discovery.url)
            .map_err(|_| failure("Invalid Texas resource API URL"))?;
        url.query_pairs_mut()
            .append_pair("area_type_id", id)
            .append_pair("resource_type_abbreviation", "SM-LPC")
            .append_pair("limit", "1000");
        let mut next = Some(url.to_string());
        let mut pages = HashSet::new();
        while let Some(url) = next {
            if !pages.insert(url.clone()) {
                return Err(failure("Texas resource pagination formed a cycle"));
            }
            let page = session.json(&url)?;
            let resources = page
                .get("results")
                .and_then(Value::as_array)
                .ok_or_else(|| failure("Texas API omitted resource results"))?;
            for resource in resources {
                if resource.get("area_type_id").and_then(Value::as_str) != Some(id) {
                    return Err(failure("Texas API ignored requested spatial area filter"));
                }
                if !resource
                    .get("resource_type_abbreviation")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind == "SM-LPC" || kind == "LPC")
                {
                    continue;
                }
                let collection = resource
                    .get("collection_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !collections.is_empty() && !collections.contains(collection) {
                    continue;
                }
                let Some(url) = resource.get("resource").and_then(Value::as_str) else {
                    continue;
                };
                let mut spec = reference(source);
                spec.url = url.into();
                spec.bbox = bounds;
                result.assets.push(remote(
                    resource
                        .get("resource_id")
                        .and_then(text_id)
                        .unwrap_or_else(|| url.into()),
                    collection.into(),
                    AssetKind::Las,
                    spec,
                    None,
                    0,
                ));
            }
            check_assets(&result.assets)?;
            next = page
                .get("next")
                .and_then(Value::as_str)
                .and_then(|href| join(&url, href));
        }
    }
    Ok(result)
}
pub(super) fn usgs_staged(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let endpoint = source
        .discovery
        .parameters
        .get("spatial_index_url")
        .and_then(Value::as_str)
        .unwrap_or("https://tnmaccess.nationalmap.gov/api/v1/products");
    let mut output = Discovery {
        complete: true,
        ..Default::default()
    };
    let mut seen = HashSet::new();
    for offset in (0..MAX_ASSETS).step_by(100) {
        let mut url =
            reqwest::Url::parse(endpoint).map_err(|_| failure("Invalid USGS product-index URL"))?;
        url.query_pairs_mut()
            .append_pair("datasets", "Lidar Point Cloud (LPC)")
            .append_pair(
                "bbox",
                &area
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            )
            .append_pair("max", "100")
            .append_pair("offset", &offset.to_string())
            .append_pair("outputFormat", "JSON");
        let page = session.json(url.as_str())?;
        let items = page
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(|| failure("USGS product index omitted items"))?;
        for item in items {
            let Some(href) = item.get("downloadURL").and_then(Value::as_str) else {
                continue;
            };
            if !seen.insert(href.to_string()) {
                return Err(failure("USGS product-index pagination repeated a tile"));
            }
            let href = if source.id == "usgs-3dep-rockyweb" {
                let Some(path) =
                    href.strip_prefix("https://prd-tnm.s3.amazonaws.com/StagedProducts/")
                else {
                    note(
                        &mut output,
                        "USGS product tile has no verified RockyWeb delivery mapping; its S3 route was not substituted",
                    );
                    continue;
                };
                format!("https://rockyweb.usgs.gov/vdelivery/Datasets/Staged/{path}")
            } else {
                href.to_string()
            };
            let bounds = item
                .get("boundingBox")
                .and_then(geometry_bbox)
                .or_else(|| geometry_bbox(item));
            if !intersects(bounds, area) {
                continue;
            }
            let Some(k) = kind(&href, "") else { continue };
            if !matches!(k, AssetKind::Las | AssetKind::Copc) {
                continue;
            }
            let mut spec = reference(source);
            spec.url = href.clone();
            spec.bbox = bounds;
            output.assets.push(remote(
                item.get("sourceId").and_then(text_id).unwrap_or(href),
                item.get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(&source.id)
                    .into(),
                k,
                spec,
                None,
                item.get("dateCreated")
                    .and_then(Value::as_str)
                    .map(project_year)
                    .unwrap_or(0),
            ));
        }
        check_assets(&output.assets)?;
        if items.len() < 100 {
            return Ok(output);
        }
    }
    note(
        &mut output,
        "USGS spatial tile-index inventory reached its asset budget",
    );
    Ok(output)
}

pub(super) fn opentopography(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    if let Some(prefix) = source
        .discovery
        .parameters
        .get("prefix")
        .and_then(Value::as_str)
    {
        let endpoint = source
            .discovery
            .parameters
            .get("s3_endpoint")
            .and_then(Value::as_str)
            .unwrap_or("https://opentopography.s3.sdsc.edu");
        let bucket = source
            .discovery
            .parameters
            .get("bucket")
            .and_then(Value::as_str)
            .unwrap_or("pc-bulk");
        let mut next = source.clone();
        next.discovery.url = format!("{endpoint}/{bucket}?prefix={prefix}");
        return indexes::s3(&next, area, session);
    }
    if source.product == "dsm" {
        return Err(failure(
            "OpenTopography raster product needs a verified original DSM/DTM delivery pair; a point-cloud collection is not a raster binding",
        ));
    }
    let target = reqwest::Url::parse(&source.discovery.url)
        .map_err(|_| failure("Invalid OpenTopography collection URL"))?
        .query_pairs()
        .find(|(key, _)| key == "opentopoID" || key == "otCollectionID")
        .map(|(_, value)| value.into_owned())
        .map(|id| {
            if let Some(id) = id.strip_prefix("OT.") {
                format!("OTLAS.{id}")
            } else {
                id
            }
        });
    let mut url = reqwest::Url::parse("https://portal.opentopography.org/API/otCatalog")
        .map_err(|_| failure("Invalid OpenTopography API URL"))?;
    url.query_pairs_mut()
        .append_pair("productFormat", "PointCloud")
        .append_pair("minx", &area[0].to_string())
        .append_pair("miny", &area[1].to_string())
        .append_pair("maxx", &area[2].to_string())
        .append_pair("maxy", &area[3].to_string())
        .append_pair("detail", "true")
        .append_pair("outputFormat", "JSON")
        .append_pair("include_federated", "false");
    let catalog = session.json(url.as_str())?;
    let datasets = catalog
        .get("Datasets")
        .and_then(Value::as_array)
        .ok_or_else(|| failure("OpenTopography original-host catalog omitted datasets"))?;
    let mut output = Discovery {
        complete: true,
        ..Default::default()
    };
    for entry in datasets {
        let dataset = entry.get("Dataset").unwrap_or(entry);
        let id = dataset
            .pointer("/identifier/value")
            .and_then(Value::as_str)
            .unwrap_or("");
        if target.as_deref().is_some_and(|wanted| wanted != id) {
            continue;
        }
        let Some(prefix) = dataset
            .get("alternateName")
            .and_then(Value::as_str)
            .filter(|prefix| {
                !prefix.is_empty()
                    && prefix
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            })
        else {
            note(
                &mut output,
                "Original OpenTopography collection has no usable bulk-storage prefix",
            );
            continue;
        };
        let mut next = source.clone();
        next.discovery.url = format!("https://opentopography.s3.sdsc.edu/pc-bulk?prefix={prefix}/");
        next.discovery.parameters.remove("bucket");
        next.discovery.parameters.remove("prefix");
        next.discovery.parameters.remove("s3_endpoint");
        match indexes::s3(&next, area, session) {
            Ok(mut found) => {
                for asset in &mut found.assets {
                    asset.acquisition_id = id.into();
                }
                output.assets.append(&mut found.assets);
                output.complete &= found.complete;
                output.notes.append(&mut found.notes);
            }
            Err(error) if crate::engine::lidar::report::fatal(&error) => return Err(error),
            Err(error) => note(
                &mut output,
                format!(
                    "OpenTopography original bulk delivery unavailable: {}",
                    error.detail
                ),
            ),
        }
    }
    Ok(output)
}

/// Public first-generation Minnesota county LAZ archives, selected through the
/// same official county index used by the MnTOPO frontend. Never substitutes DEM.
pub(super) fn minnesota(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let endpoint=source.discovery.parameters.get("county_index_url").and_then(Value::as_str).unwrap_or("https://enterprise.gisdata.mn.gov/aghost/rest/services/us_mn_state_mngeo/bdry_counties_minnesota/FeatureServer/0");
    let (counties, complete) = indexes::query_features(endpoint, area, session)?;
    let mut result = Discovery {
        complete,
        ..Default::default()
    };
    let mut seen = HashSet::new();
    for county in counties {
        let Some(name) = property(&county, "co_name").and_then(Value::as_str) else {
            note(&mut result, "Minnesota county index omitted county name");
            continue;
        };
        let name = name
            .to_ascii_lowercase()
            .replace([' ', '.'], "")
            .replace("saint", "st");
        if name.is_empty()
            || !name.bytes().all(|byte| byte.is_ascii_alphabetic())
            || !seen.insert(name.clone())
        {
            continue;
        }
        let mut next = source.clone();
        next.discovery.r#type = "http_directory".into();
        next.discovery.url =
            format!("https://resources.gisdata.mn.gov/pub/data/elevation/lidar/county/{name}/laz/");
        match indexes::inventory(&next, area, session) {
            Ok(mut found) => {
                result.assets.append(&mut found.assets);
                result.complete &= found.complete;
                result.notes.append(&mut found.notes);
            }
            Err(error) if crate::engine::lidar::report::fatal(&error) => return Err(error),
            Err(error) => note(
                &mut result,
                format!(
                    "Minnesota county first-generation point archive unavailable: {}",
                    error.detail
                ),
            ),
        }
        check_assets(&result.assets)?;
    }
    Ok(result)
}
pub(super) fn ohio(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let endpoint = source
        .discovery
        .parameters
        .get("tile_index_url")
        .and_then(Value::as_str)
        .unwrap_or("https://maps.ohio.gov/arcgis/rest/services/OGRIP/OSIPDownloads/MapServer");
    let mut result = Discovery {
        complete: true,
        ..Default::default()
    };
    for layer in [0, 1, 4, 5] {
        let (features, complete) =
            indexes::query_features(&format!("{endpoint}/{layer}"), area, session)?;
        result.complete &= complete;
        for feature in features {
            let Some(flag) = property(&feature, "LIDAR").and_then(Value::as_str) else {
                continue;
            };
            if flag == "N" || flag.is_empty() {
                continue;
            }
            let Some(folder) = property(&feature, "FOLDER").and_then(Value::as_str) else {
                note(&mut result, "Ohio lidar tile omitted archive folder");
                continue;
            };
            let Some(tile) = property(&feature, "TILE").and_then(Value::as_str) else {
                note(&mut result, "Ohio lidar tile omitted tile identifier");
                continue;
            };
            if !folder
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b' '))
                || !tile
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            {
                return Err(failure(
                    "Ohio tile index contains invalid archive path components",
                ));
            }
            let mut spec = reference(source);
            spec.url = format!(
                "https://gis1.oit.ohio.gov/ZIPARCHIVES_II/ELEVATION/LIDAR/{folder}/{tile}_LAS.zip"
            );
            spec.bbox = geometry_bbox(&feature);
            result.assets.push(remote(
                format!("{layer}/{tile}"),
                format!("{folder}/{flag}"),
                AssetKind::Las,
                spec,
                None,
                flag.parse().unwrap_or(0),
            ));
        }
        check_assets(&result.assets)?;
    }
    note(
        &mut result,
        "Official OSIP II lidar tile index searched; older OSIP I and later 3DEP archive branches are not yet spatially bound, so this program inventory is partial",
    );
    Ok(result)
}

/// ND's official portal requires an anonymous PHP cookie plus an expiring
/// "goop" form token. Both stay in this short-lived worker session; only
/// permanent HTTPS file URLs become acquisition descriptions.
pub(super) fn north_dakota(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    use crate::engine::lidar::net::controlled::{self, HttpOptions, TransferRequest};
    use reqwest::{
        Method, StatusCode,
        header::{CONTENT_TYPE, COOKIE, HeaderMap, HeaderValue, SET_COOKIE},
    };
    struct Anonymous {
        origin: String,
        cookies: HashMap<String, String>,
    }
    impl Anonymous {
        fn request(
            &mut self,
            url: &str,
            fields: Option<&[(String, String)]>,
            session: &mut Session<'_>,
        ) -> SurfaceResult<Vec<u8>> {
            session.request()?;
            let target = reqwest::Url::parse(url).map_err(|_| failure("Invalid ND portal URL"))?;
            if target.origin().ascii_serialization() != self.origin {
                return Err(failure(
                    "ND anonymous session cannot cross a provider origin",
                ));
            }
            let mut headers = HeaderMap::new();
            if !self.cookies.is_empty() {
                let mut cookies: Vec<_> = self.cookies.iter().collect();
                cookies.sort_by_key(|(key, _)| *key);
                let cookie = cookies
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect::<Vec<_>>()
                    .join("; ");
                headers.insert(
                    COOKIE,
                    HeaderValue::from_str(&cookie)
                        .map_err(|_| failure("Invalid anonymous portal cookie"))?,
                );
            }
            let body = if let Some(fields) = fields {
                let mut encoded = reqwest::Url::parse("https://localhost/")
                    .map_err(|_| failure("Invalid form encoder"))?;
                encoded
                    .query_pairs_mut()
                    .extend_pairs(fields.iter().map(|(key, value)| (key, value)));
                headers.insert(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/x-www-form-urlencoded"),
                );
                Some(encoded.query().unwrap_or("").as_bytes().to_vec())
            } else {
                None
            };
            let request = TransferRequest {
                url,
                download_type: "LiDAR portal inventory",
                bounds: session.context.bounds,
                resolution: "metadata",
                error_code: SurfaceErrorCode::CatalogUnavailable,
                timeout: std::time::Duration::from_secs(90),
                max_response_bytes: MAX_DOCUMENT_BYTES,
            };
            let options = HttpOptions {
                method: if body.is_some() {
                    Method::POST
                } else {
                    Method::GET
                },
                headers,
                display_url: url,
                expected_status: StatusCode::OK,
                body,
            };
            let batch = crate::engine::lidar::net::current_transfer_batch();
            let response = controlled::request_controlled(
                &request,
                &options,
                session.context,
                batch.as_deref(),
            )?;
            for cookie in response.headers.get_all(SET_COOKIE) {
                if let Ok(cookie) = cookie.to_str()
                    && let Some((name, value)) = cookie
                        .split(';')
                        .next()
                        .and_then(|value| value.split_once('='))
                {
                    if name.len() > 128 || value.len() > 4096 || self.cookies.len() >= 16 {
                        return Err(failure("Anonymous portal cookie allowance exceeded"));
                    }
                    self.cookies.insert(name.into(), value.into());
                }
            }
            session.count(response.body.as_slice().len())?;
            Ok(response.body.as_slice().to_vec())
        }
        fn json(
            &mut self,
            url: &str,
            fields: &[(String, String)],
            session: &mut Session<'_>,
        ) -> SurfaceResult<Value> {
            let bytes = self.request(url, Some(fields), session)?;
            let value: Value = serde_json::from_slice(&bytes)
                .map_err(|_| failure("ND portal returned invalid JSON"))?;
            if value.get("stat").and_then(Value::as_str) != Some("NICE") {
                return Err(failure(
                    "ND portal declined the anonymous spatial data request",
                ));
            }
            Ok(value)
        }
    }
    let base = source
        .discovery
        .parameters
        .get("portal_url")
        .and_then(Value::as_str)
        .unwrap_or("https://lidar.dwr.nd.gov/");
    let parsed = reqwest::Url::parse(base).map_err(|_| failure("Invalid ND portal URL"))?;
    let mut anonymous = Anonymous {
        origin: parsed.origin().ascii_serialization(),
        cookies: HashMap::new(),
    };
    let page = String::from_utf8(anonymous.request(base, None, session)?)
        .map_err(|_| failure("ND portal page is not UTF-8"))?;
    static TOKEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?i)tstr\s*=\s*["']goop=([^"']+)["']"#)
            .expect("constant ND session-token pattern")
    });
    let token = TOKEN
        .captures(&page)
        .and_then(|capture| capture.get(1))
        .map(|value| value.as_str().to_string())
        .filter(|token| token.len() <= 256 && !token.is_empty())
        .ok_or_else(|| failure("ND portal omitted its anonymous session token"))?;
    let available = join(base, "php/getAvailableAerial.php")
        .ok_or_else(|| failure("Invalid ND query endpoint"))?;
    let all = anonymous.json(
        &available,
        &[
            ("goop".into(), token),
            ("getall".into(), "true".into()),
            ("stat".into(), "0".into()),
        ],
        session,
    )?;
    let token = all
        .get("token")
        .and_then(Value::as_str)
        .filter(|token| token.len() <= 256)
        .ok_or_else(|| failure("ND portal omitted updated anonymous session token"))?;
    let frame = crate::engine::lidar::remote::crs::Transform::new(2266)?;
    let mut extent = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for step in 0..=16 {
        let fraction = step as f64 / 16.;
        let x = area[0] + (area[2] - area[0]) * fraction;
        let y = area[1] + (area[3] - area[1]) * fraction;
        for (lon, lat) in [(x, area[1]), (x, area[3]), (area[0], y), (area[2], y)] {
            let (x, y) = frame.to_source(lon, lat)?;
            extent[0] = extent[0].min(x);
            extent[1] = extent[1].min(y);
            extent[2] = extent[2].max(x);
            extent[3] = extent[3].max(y);
        }
    }
    let selected = anonymous.json(
        &available,
        &[
            ("goop".into(), token.into()),
            (
                "mapext".into(),
                extent
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("|"),
            ),
            ("stat".into(), "0".into()),
        ],
        session,
    )?;
    let projects = selected
        .get("projects")
        .and_then(Value::as_array)
        .ok_or_else(|| failure("ND portal spatial query omitted projects"))?;
    let download = join(base, "php/downloadAerial.php")
        .ok_or_else(|| failure("Invalid ND download-list endpoint"))?;
    let mut result = Discovery {
        complete: true,
        ..Default::default()
    };
    for project in projects {
        if project.get("status").and_then(Value::as_str) != Some("Completed") {
            continue;
        }
        let Some(name) = project.get("project").and_then(Value::as_str) else {
            continue;
        };
        let files = anonymous.json(
            &download,
            &[
                ("projects".into(), name.into()),
                ("type".into(), "LAS,LAS_Classified".into()),
            ],
            session,
        )?;
        let groups = files
            .get("project")
            .and_then(Value::as_array)
            .ok_or_else(|| failure("ND portal omitted permanent file URL groups"))?;
        for group in groups {
            let Some(path) = group.get("httpPath").and_then(Value::as_str) else {
                note(&mut result, "ND project omitted permanent HTTPS data path");
                continue;
            };
            let directory = join(base, &format!("{}/", path.trim_end_matches('/')))
                .ok_or_else(|| failure("Invalid ND data directory"))?;
            let Some(files) = group.get("files").and_then(Value::as_array) else {
                continue;
            };
            for file in files {
                let Some(filename) = file.get("file").and_then(Value::as_str) else {
                    continue;
                };
                let Some(url) = join(&directory, filename) else {
                    continue;
                };
                let Some(kind) = kind(&url, "") else { continue };
                if !matches!(kind, AssetKind::Las | AssetKind::Copc) {
                    continue;
                }
                let mut spec = reference(source);
                spec.url = url;
                if let Some(bounds) = file.get("bounds").and_then(Value::as_str) {
                    let values: Vec<_> = bounds
                        .split([',', '|'])
                        .filter_map(|value| value.trim().parse::<f64>().ok())
                        .collect();
                    if values.len() == 4 {
                        let mut geographic = [
                            f64::INFINITY,
                            f64::INFINITY,
                            f64::NEG_INFINITY,
                            f64::NEG_INFINITY,
                        ];
                        for (x, y) in [
                            (values[0], values[1]),
                            (values[0], values[3]),
                            (values[2], values[1]),
                            (values[2], values[3]),
                        ] {
                            let (lon, lat) = frame.to_wgs84(x, y)?;
                            geographic[0] = geographic[0].min(lon);
                            geographic[1] = geographic[1].min(lat);
                            geographic[2] = geographic[2].max(lon);
                            geographic[3] = geographic[3].max(lat);
                        }
                        spec.bbox = valid_bounds(geographic);
                    }
                }
                if let Some(datum) = project.get("v_datum").and_then(Value::as_str) {
                    let lower = datum.to_ascii_lowercase();
                    if lower.contains("units-meters") {
                        spec.vertical_scale_m = Some(1.0)
                    } else if lower.contains("units-us-survey-feet") {
                        spec.vertical_scale_m = Some(1200. / 3937.)
                    }
                    spec.vertical_datum = Some(datum.into());
                }
                if intersects(spec.bbox, area) {
                    result.assets.push(remote(
                        filename.into(),
                        name.into(),
                        kind,
                        spec,
                        None,
                        project
                            .get("start_date")
                            .and_then(Value::as_str)
                            .map(project_year)
                            .unwrap_or(0),
                    ));
                }
            }
            check_assets(&result.assets)?;
        }
    }
    header_filter(result, area, session)
}

pub(super) fn louisiana(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let doc = session.json(&source.discovery.url)?;
    let features = doc
        .get("features")
        .and_then(Value::as_array)
        .ok_or_else(|| failure("LSU quarter-quad index omitted features"))?;
    let mut result=Discovery{complete:true,notes:vec!["LSU raw/edited CSV layout and EPSG26915 XY metres / NAVD88 GEOID99 Z feet: https://atlas.ga.lsu.edu/datasets/lidar2000/ ; URL templates: https://maps.ga.lsu.edu/lidar2000/settings.js".into()],..Default::default()};
    for feature in features {
        session.context.check()?;
        let bounds = geometry_bbox(feature);
        if !intersects(bounds, area) {
            continue;
        }
        let quad = property(feature, "QUAD")
            .and_then(Value::as_str)
            .ok_or_else(|| failure("LSU tile omitted QUAD"))?;
        let quadrant = property(feature, "QQ")
            .and_then(Value::as_str)
            .ok_or_else(|| failure("LSU tile omitted QQ"))?
            .to_ascii_lowercase();
        if quad.len() != 7
            || !quad.bytes().all(|byte| byte.is_ascii_digit())
            || !matches!(quadrant.as_str(), "nw" | "ne" | "sw" | "se")
        {
            return Err(failure("LSU quarter-quad identifier is invalid"));
        }
        let id = format!("{quad}{quadrant}");
        let mut surface = reference(source);
        surface.url =
            format!("https://data.ga.lsu.edu/lidar/2000_state/la_lidar_points_raw/{id}_raw.zip");
        surface.epsg = Some(26915);
        surface.vertical_scale_m = Some(0.3048);
        surface.vertical_datum = Some("NAVD88 (GEOID99)".into());
        surface.bbox = bounds;
        let mut ground = surface.clone();
        ground.url = format!(
            "https://data.ga.lsu.edu/lidar/2000_state/la_lidar_points_edited/{id}_edited.zip"
        );
        let task = property(feature, "TASK")
            .and_then(text_id)
            .unwrap_or_else(|| id.clone());
        result.assets.push(remote(
            format!("{}/{}", source.id, id),
            format!("LSU2000/task-{task}"),
            AssetKind::CsvPair,
            surface,
            Some(ground),
            0,
        ));
        check_assets(&result.assets)?;
    }
    Ok(result)
}
pub(super) fn montana(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let endpoint = source
        .discovery
        .parameters
        .get("project_index_url")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{}/2", source.discovery.url.trim_end_matches('/')));
    let (projects, complete) = indexes::query_features(&endpoint, area, session)?;
    let mut result = Discovery {
        complete,
        ..Default::default()
    };
    static LINKS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?i)href\s*=\s*["']([^"']+)["']"#)
            .expect("constant directory link pattern")
    });
    for project in projects {
        if !property(&project, "DSM")
            .and_then(Value::as_str)
            .is_some_and(|value| value.to_ascii_lowercase().starts_with("available"))
        {
            continue;
        }
        let Some(directory) = property(&project, "ProjectDownload").and_then(Value::as_str) else {
            note(
                &mut result,
                "Montana DSM project omitted download directory",
            );
            continue;
        };
        let directory = format!("{}/", directory.trim_end_matches('/'));
        let listing = session.text(&directory)?;
        let Some(mosaics) = LINKS
            .captures_iter(&listing)
            .filter_map(|capture| join(&directory, &capture[1]))
            .find(|url| {
                url.trim_end_matches('/')
                    .to_ascii_lowercase()
                    .ends_with("/mosaics")
            })
        else {
            note(
                &mut result,
                "Montana project has no published numerical mosaic directory",
            );
            continue;
        };
        let mosaics = format!("{}/", mosaics.trim_end_matches('/'));
        let listing = session.text(&mosaics)?;
        let mut surfaces = Vec::new();
        let mut grounds = Vec::new();
        for capture in LINKS.captures_iter(&listing) {
            let Some(url) = join(&mosaics, &capture[1]) else {
                continue;
            };
            let Some(path) = reqwest::Url::parse(&url).ok().and_then(|url| {
                url.path_segments()
                    .and_then(|mut parts| parts.next_back())
                    .map(str::to_owned)
            }) else {
                continue;
            };
            let stem = path
                .rsplit_once('.')
                .map_or(path.as_str(), |(stem, _)| stem)
                .to_ascii_lowercase();
            if !path.to_ascii_lowercase().ends_with(".zip")
                && !path.to_ascii_lowercase().ends_with(".tif")
                && !path.to_ascii_lowercase().ends_with(".tiff")
            {
                continue;
            }
            let mut spec = reference(source);
            spec.url = url;
            spec.bbox = geometry_bbox(&project);
            spec.epsg = property(&project, "NativeProjectedCoordSys")
                .and_then(Value::as_str)
                .and_then(|value| value.parse().ok())
                .or(spec.epsg);
            spec.vertical_scale_m = property(&project, "NativeVerticalUnits")
                .and_then(Value::as_str)
                .and_then(units)
                .or(spec.vertical_scale_m);
            spec.vertical_datum = property(&project, "NativeVerticalDatum")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or(spec.vertical_datum);
            if stem == "dsm" || stem.ends_with("_dsm") {
                surfaces.push(spec)
            } else if matches!(stem.as_str(), "hfdem" | "dem" | "dtm")
                || stem.ends_with("_hfdem")
                || stem.ends_with("_dtm")
            {
                grounds.push(spec)
            }
        }
        if surfaces.len() != 1 || grounds.len() != 1 {
            note(
                &mut result,
                "Montana project does not expose one unambiguous same-acquisition DSM/ground mosaic pair",
            );
            continue;
        }
        let id = property(&project, "ProjectName")
            .and_then(Value::as_str)
            .unwrap_or(directory.as_str())
            .to_string();
        let year = property(&project, "Year_Collected")
            .and_then(Value::as_u64)
            .and_then(|year| u16::try_from(year).ok())
            .unwrap_or(0);
        result.assets.push(remote(
            format!("{}/{}", source.id, id),
            id,
            AssetKind::RasterPair,
            surfaces.remove(0),
            Some(grounds.remove(0)),
            year,
        ));
        check_assets(&result.assets)?;
    }
    Ok(result)
}

pub(super) fn vermont(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let base=source.discovery.parameters.get("tile_index_url").and_then(Value::as_str).unwrap_or("https://maps.vcgi.vermont.gov/arcgis/rest/services/VCGI_services/OPENDATA_TileIndexes_WM_NOCACHE_v1/MapServer");
    let catalog = session.json(&format!("{base}?f=json"))?;
    let layers = catalog
        .get("layers")
        .and_then(Value::as_array)
        .ok_or_else(|| failure("Vermont tile-index service omitted layers"))?;
    let mut result = Discovery {
        complete: true,
        ..Default::default()
    };
    for layer in layers {
        let Some(name) = layer.get("name").and_then(Value::as_str) else {
            continue;
        };
        let suffix = if let Some(suffix) = name.strip_prefix("Index_ElevationOther_DSMFR") {
            suffix
        } else if let Some(suffix) = name.strip_prefix("Index_ElevationOther_DSM") {
            if suffix.starts_with("LR") {
                continue;
            }
            suffix
        } else {
            continue;
        };
        let ground = ["DEMHF", "DEMHE", "DEM"].iter().find_map(|product| {
            layers.iter().find(|layer| {
                layer.get("name").and_then(Value::as_str)
                    == Some(format!("Index_ElevationDEM_{product}{suffix}").as_str())
            })
        });
        let Some(ground) = ground else {
            note(
                &mut result,
                "Vermont DSM layer has no same-resolution/year terrain index",
            );
            continue;
        };
        let (Some(surface_id), Some(ground_id)) = (
            layer.get("id").and_then(Value::as_u64),
            ground.get("id").and_then(Value::as_u64),
        ) else {
            continue;
        };
        let (surfaces, s_complete) =
            indexes::query_features(&format!("{base}/{surface_id}"), area, session)?;
        let (grounds, g_complete) =
            indexes::query_features(&format!("{base}/{ground_id}"), area, session)?;
        result.complete &= s_complete && g_complete;
        let mut by_tile: HashMap<String, Vec<&Value>> = HashMap::new();
        for ground in &grounds {
            if let Some(tile) = property(ground, "TILENUM").and_then(text_id) {
                by_tile.entry(tile).or_default().push(ground);
            }
        }
        for surface in surfaces {
            let Some(tile) = property(&surface, "TILENUM").and_then(text_id) else {
                note(&mut result, "Vermont surface index omitted tile identifier");
                continue;
            };
            let Some(grounds) = by_tile.get(&tile).filter(|grounds| grounds.len() == 1) else {
                note(
                    &mut result,
                    "Vermont DSM tile has no unique matching terrain tile",
                );
                continue;
            };
            let make = |record: &Value| -> SurfaceResult<AssetSpec> {
                let href = property(record, "DOWNLOAD_G")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        failure("Vermont index omitted its numerical GeoTIFF cloud URL")
                    })?;
                io::canonical_url(href)?;
                if !matches!(kind(href, ""), Some(AssetKind::RasterPair)) {
                    return Err(failure("Vermont cloud tile is not a numerical GeoTIFF"));
                }
                let mut spec = reference(source);
                spec.url = href.into();
                spec.bbox = geometry_bbox(record);
                Ok(spec)
            };
            let mut surface = make(&surface)?;
            let mut ground = make(grounds[0])?;
            let bounds = surface.bbox.zip(ground.bbox).and_then(|(s, g)| {
                valid_bounds([
                    s[0].max(g[0]),
                    s[1].max(g[1]),
                    s[2].min(g[2]),
                    s[3].min(g[3]),
                ])
            });
            surface.bbox = bounds;
            ground.bbox = bounds;
            result.assets.push(remote(
                format!("{surface_id}/{tile}"),
                format!("VCGI/{suffix}"),
                AssetKind::RasterPair,
                surface,
                Some(ground),
                project_year(suffix),
            ));
            check_assets(&result.assets)?;
        }
    }
    Ok(result)
}

/// The SDGS public inventory publishes one point archive per county survey.
/// County envelopes narrow the inventory; the ZIP reader subsequently selects
/// actual LAS/LAZ members by their header bounds.
pub(super) fn south_dakota(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let county_index = source.discovery.parameters.get("county_index_url")
        .and_then(Value::as_str).unwrap_or("https://tigerweb.geo.census.gov/arcgis/rest/services/TIGERweb/State_County/MapServer/1");
    let root = source
        .discovery
        .parameters
        .get("archive_url")
        .and_then(Value::as_str)
        .unwrap_or("https://gis.usd.edu/lidar/statewide/");
    let root = format!("{}/", root.trim_end_matches('/'));
    let (counties, complete) = indexes::query_features(county_index, area, session)?;
    let mut result = Discovery {
        complete,
        ..Default::default()
    };
    static LINKS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?i)href\s*=\s*["']([^"']+)["']"#)
            .expect("constant directory link pattern")
    });
    let normalized = |text: &str| {
        text.chars()
            .filter(char::is_ascii_alphanumeric)
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    let listing = session.text(&root)?;
    let directories: Vec<_> = LINKS
        .captures_iter(&listing)
        .filter_map(|capture| join(&root, &capture[1]))
        .filter(|url| url.starts_with(&root) && url != &root && url.ends_with('/'))
        .collect();
    for county in counties {
        if property(&county, "STATE").and_then(text_id).as_deref() != Some("46") {
            continue;
        }
        let Some(name) = property(&county, "BASENAME")
            .or_else(|| property(&county, "NAME"))
            .and_then(Value::as_str)
        else {
            note(
                &mut result,
                "South Dakota spatial county record omitted its name",
            );
            continue;
        };
        let name = normalized(name.trim_end_matches(" County"));
        let Some(directory) = directories.iter().find(|url| {
            let folder = url
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or_default();
            normalized(folder) == name
                || (name == "oglalalakota" && normalized(folder) == "shannon")
        }) else {
            note(
                &mut result,
                "South Dakota intersected county has no public survey directory",
            );
            continue;
        };
        let mut pending = std::collections::VecDeque::from([(directory.clone(), 0usize)]);
        let mut visited = std::collections::HashSet::new();
        let mut found = false;
        while let Some((page, depth)) = pending.pop_front() {
            session.context.check()?;
            if !visited.insert(page.clone()) {
                continue;
            }
            let listing = session.text(&page)?;
            for capture in LINKS.captures_iter(&listing) {
                let Some(url) =
                    join(&page, &capture[1]).filter(|url| url.starts_with(directory.as_str()))
                else {
                    continue;
                };
                let lower = url.to_ascii_lowercase();
                if lower.ends_with("/laz.zip") || lower.ends_with("/las.zip") {
                    let mut spec = reference(source);
                    spec.url = url.clone();
                    spec.bbox = geometry_bbox(&county);
                    result.assets.push(remote(
                        url,
                        page.clone(),
                        AssetKind::Las,
                        spec,
                        None,
                        project_year(&page),
                    ));
                    found = true;
                    check_assets(&result.assets)?;
                } else if url.ends_with('/')
                    && url != page
                    && depth < 3
                    && !lower.contains("metadata")
                    && !lower.contains("tile_index")
                {
                    if pending.len().saturating_add(visited.len()) >= MAX_PAGES {
                        return Err(bounded(
                            "South Dakota county survey directory count exceeds limit",
                        ));
                    }
                    pending.push_back((url, depth + 1));
                }
            }
        }
        if !found {
            note(
                &mut result,
                "South Dakota county has no published LAS/LAZ survey archive",
            );
        }
    }
    Ok(result)
}
