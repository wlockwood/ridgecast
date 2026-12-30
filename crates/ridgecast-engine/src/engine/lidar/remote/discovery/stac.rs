//! Static and API STAC traversal, including POST pagination and exact raster pairs.
use super::*;

#[derive(Clone)]
struct Item {
    value: Value,
    base: String,
}

fn acquisition(item: &Value) -> Option<String> {
    property(item, "3dep:usgs_id")
        .or_else(|| property(item, "survey_id"))
        .or_else(|| property(item, "project_id"))
        .and_then(text_id)
}
fn year(source: &LidarSource, item: &Value) -> u16 {
    ["start_datetime", "datetime", "end_datetime"]
        .iter()
        .find_map(|key| {
            property(item, key)
                .and_then(Value::as_str)
                .and_then(|s| s.get(..4))
                .and_then(|s| s.parse().ok())
        })
        .unwrap_or_else(|| source.quality.acquisition_years.map_or(0, |v| v[1]))
}
fn role(key: &str, asset: &Value) -> Option<bool> {
    let title = asset.get("title").and_then(Value::as_str).unwrap_or("");
    let href = asset.get("href").and_then(Value::as_str).unwrap_or("");
    // Hostnames and parent directories can contain unrelated "dem" tokens
    // (for example NRCan's canelevation-dem bucket). Interpret the asset's
    // explicit key and title before its filename, never its host name.
    let path = reqwest::Url::parse(href)
        .ok()
        .map(|url| url.path().to_owned())
        .unwrap_or_else(|| href.to_string());
    let filename = path.rsplit('/').next().unwrap_or("");
    let label = format!("{key} {title} {filename}").to_ascii_lowercase();
    if [
        "hillshade",
        "thumbnail",
        "overview",
        "intensity",
        "orthophoto",
    ]
    .iter()
    .any(|word| label.contains(word))
    {
        return None;
    }
    let classify = |text: &str| {
        let words: Vec<_> = text.split(|c: char| !c.is_ascii_alphanumeric()).collect();
        if words
            .iter()
            .any(|word| matches!(*word, "dtm" | "dem" | "ground" | "bareearth"))
        {
            Some(true)
        } else if words
            .iter()
            .any(|word| matches!(*word, "dsm" | "surface" | "chm" | "ndsm" | "height"))
        {
            Some(false)
        } else {
            None
        }
    };
    classify(&label).or_else(|| classify(&path.to_ascii_lowercase()))
}
fn selected<'a>(source: &LidarSource, item: &'a Value) -> Vec<(&'a String, &'a Value)> {
    let Some(assets) = item.get("assets").and_then(Value::as_object) else {
        return Vec::new();
    };
    if source.discovery.asset_keys.is_empty() {
        assets.iter().collect()
    } else {
        source
            .discovery
            .asset_keys
            .iter()
            .filter_map(|key| assets.get_key_value(key))
            .collect()
    }
}
pub(super) fn feature_assets(source: &LidarSource, item: &Value, base: &str) -> Vec<RemoteAsset> {
    let id = item
        .get("id")
        .and_then(text_id)
        .unwrap_or_else(|| base.into());
    let acquisition = acquisition(item).unwrap_or_else(|| id.clone());
    selected(source, item)
        .into_iter()
        .filter_map(|(key, asset)| {
            let spec = asset_spec(source, item, asset, base)?;
            let mut k = kind(
                &spec.url,
                asset.get("type").and_then(Value::as_str).unwrap_or(""),
            )?;
            if source.product == "height_above_ground" && matches!(k, AssetKind::RasterPair) {
                k = AssetKind::HeightRaster
            }
            if !wanted(source, k) {
                return None;
            }
            let label = format!(
                "{key} {}",
                asset.get("title").and_then(Value::as_str).unwrap_or("")
            )
            .to_ascii_lowercase();
            if [
                "thumbnail",
                "hillshade",
                "overview",
                "intensity",
                "metadata",
            ]
            .iter()
            .any(|word| label.contains(word))
            {
                return None;
            }
            if matches!(k, AssetKind::RasterPair) && role(key, asset) == Some(true) {
                return None;
            }
            Some(remote(
                format!("{id}/{key}"),
                acquisition.clone(),
                k,
                spec,
                None,
                year(source, item),
            ))
        })
        .collect()
}

/// Cross-collection pairing requires a named acquisition and a fully declared
/// pixel grid. Geometry overlap or a shared year alone cannot prove a pair.
fn pair_key(item: &Value, asset: &Value) -> Option<String> {
    let survey = acquisition(item)?;
    let shape = property(asset, "proj:shape").or_else(|| property(item, "proj:shape"))?;
    let transform =
        property(asset, "proj:transform").or_else(|| property(item, "proj:transform"))?;
    let code = epsg(asset).or_else(|| epsg(item))?;
    let bounds = geometry_bbox(asset).or_else(|| geometry_bbox(item))?;
    Some(json!([survey, shape, transform, code, bounds]).to_string())
}
fn surface_collection(source: &LidarSource, item: &Value) -> bool {
    source.discovery.collections.is_empty()
        || item
            .get("collection")
            .and_then(Value::as_str)
            .is_some_and(|c| source.discovery.collections.iter().any(|v| v == c))
}
fn ground_candidates<'a>(source: &LidarSource, item: &'a Item) -> Vec<(&'a Value, AssetSpec)> {
    selected(source, &item.value)
        .into_iter()
        .filter_map(|(_, asset)| {
            let spec = asset_spec(source, &item.value, asset, &item.base)?;
            matches!(
                kind(
                    &spec.url,
                    asset.get("type").and_then(Value::as_str).unwrap_or("")
                ),
                Some(AssetKind::RasterPair)
            )
            .then_some((asset, spec))
        })
        .collect()
}
fn pair_items(
    source: &LidarSource,
    items: &[Item],
    ground: Option<&LidarSource>,
) -> SurfaceResult<Discovery> {
    let mut result = Discovery {
        complete: true,
        ..Default::default()
    };
    let mut grounds: HashMap<String, Vec<AssetSpec>> = HashMap::new();
    if let Some(ground) = ground {
        for item in items {
            if !ground.discovery.collections.is_empty()
                && !item
                    .value
                    .get("collection")
                    .and_then(Value::as_str)
                    .is_some_and(|c| ground.discovery.collections.iter().any(|v| v == c))
            {
                continue;
            }
            for (asset, spec) in ground_candidates(ground, item) {
                if let Some(key) = pair_key(&item.value, asset) {
                    grounds.entry(key).or_default().push(spec)
                }
            }
        }
    }
    for item in items {
        if !surface_collection(source, &item.value) {
            continue;
        }
        if source.id == "france-ign-lidar-hd"
            && !property(&item.value, "lidarhd:procede_classement")
                .and_then(Value::as_str)
                .is_some_and(|value| value.starts_with("IGN_"))
        {
            note(
                &mut result,
                "IGN tile lacks a recognized classification process",
            );
            continue;
        }
        for mut asset in feature_assets(source, &item.value, &item.base) {
            if asset.kind != AssetKind::RasterPair {
                result.assets.push(asset);
                continue;
            }
            let selected_asset = item
                .value
                .get("assets")
                .and_then(Value::as_object)
                .and_then(|assets| {
                    assets.values().find(|value| {
                        value
                            .get("href")
                            .and_then(Value::as_str)
                            .and_then(|href| join(&item.base, href))
                            .as_deref()
                            == Some(asset.surface.url.as_str())
                    })
                });
            // DSM and DTM assets in one STAC item share the item's acquisition.
            // Readers additionally verify pixel grids and vertical references.
            let same_item = item
                .value
                .get("assets")
                .and_then(Value::as_object)
                .map(|assets| {
                    assets
                        .iter()
                        .filter(|(key, value)| role(key, value) == Some(true))
                        .filter_map(|(_, value)| {
                            let spec = asset_spec(source, &item.value, value, &item.base)?;
                            (kind(
                                &spec.url,
                                value.get("type").and_then(Value::as_str).unwrap_or(""),
                            ) == Some(AssetKind::RasterPair))
                            .then_some(spec)
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if same_item.len() == 1 {
                asset.ground = Some(same_item[0].clone());
            } else if same_item.len() > 1 {
                note(&mut result, "Ambiguous ground assets within one STAC item");
                continue;
            } else if let Some(candidates) = selected_asset
                .and_then(|selected| pair_key(&item.value, selected))
                .and_then(|key| grounds.get(&key))
            {
                let mut unique: HashSet<_> = candidates
                    .iter()
                    .map(|candidate| candidate.url.as_str())
                    .collect();
                if unique.len() != 1 {
                    note(&mut result, "Ambiguous same-survey STAC ground companions");
                    continue;
                }
                unique.clear();
                asset.ground = Some(candidates[0].clone());
            }
            if asset.ground.is_none() {
                note(
                    &mut result,
                    "STAC DSM tile has no exact matching acquisition and pixel-grid ground tile",
                );
                continue;
            }
            result.assets.push(asset);
        }
        check_assets(&result.assets)?;
    }
    Ok(result)
}

fn collection_extent(doc: &Value) -> Option<[f64; 4]> {
    let bounds = doc.pointer("/extent/spatial/bbox/0")?.as_array()?;
    if bounds.len() != 4 {
        return None;
    }
    valid_bounds([
        bounds[0].as_f64()?,
        bounds[1].as_f64()?,
        bounds[2].as_f64()?,
        bounds[3].as_f64()?,
    ])
}
pub(super) fn discover(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let ground = session.ground.clone();
    discover_with_ground(source, ground.as_ref(), area, session)
}
pub(super) fn discover_with_ground(
    source: &LidarSource,
    ground: Option<&LidarSource>,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let original = &source.discovery.url;
    let path = reqwest::Url::parse(original)
        .map_err(|_| failure("Invalid STAC URL"))?
        .path()
        .to_ascii_lowercase();
    let static_document = path.ends_with(".json")
        || matches!(
            source.discovery.r#type.as_str(),
            "static_stac" | "stac_catalog"
        );
    let initial = if static_document {
        original.clone()
    } else {
        let mut url = reqwest::Url::parse(
            source
                .discovery
                .parameters
                .get("search_url")
                .and_then(Value::as_str)
                .unwrap_or(original),
        )
        .map_err(|_| failure("Invalid STAC search URL"))?;
        if !url.path().trim_end_matches('/').ends_with("/search") {
            url.set_path(&format!("{}/search", url.path().trim_end_matches('/')));
        }
        let mut collections = source.discovery.collections.clone();
        if let Some(g) = ground {
            collections.extend(g.discovery.collections.clone())
        }
        collections.sort();
        collections.dedup();
        let mut query = url.query_pairs_mut();
        query
            .append_pair(
                "bbox",
                &area
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            )
            .append_pair("limit", "500");
        if !collections.is_empty() {
            query.append_pair("collections", &collections.join(","));
        }
        drop(query);
        url.to_string()
    };
    let mut queue = VecDeque::from([(initial, None::<Value>, false)]);
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    let mut result = Discovery {
        complete: true,
        ..Default::default()
    };
    while let Some((url, body, is_next)) = queue.pop_front() {
        session.context.check()?;
        let identity = format!(
            "{url}:{}",
            body.as_ref().map(Value::to_string).unwrap_or_default()
        );
        if !seen.insert(identity) {
            if is_next {
                note(&mut result, "STAC continuation links formed a cycle");
            }
            continue;
        }
        if queue.len() > MAX_ASSETS {
            return Err(bounded("STAC catalog link queue exceeds budget"));
        }
        let doc = match body.as_ref() {
            Some(body) => session.post_json(&url, body)?,
            None => session.json(&url)?,
        };
        if let Some(error) = doc.get("error") {
            let code = error
                .get("code")
                .or_else(|| error.get("status"))
                .and_then(Value::as_i64);
            return Err(failure(format!(
                "STAC provider rejected discovery{}",
                code.map(|code| format!(" (code {code})"))
                    .unwrap_or_default()
            )));
        }
        if !intersects(collection_extent(&doc), area) {
            continue;
        }
        if doc.get("type").and_then(Value::as_str) == Some("Feature")
            && intersects(geometry_bbox(&doc), area)
        {
            items.push(Item {
                value: doc.clone(),
                base: url.clone(),
            });
        }
        if let Some(features) = doc.get("features").and_then(Value::as_array) {
            for feature in features {
                if intersects(geometry_bbox(feature), area) {
                    items.push(Item {
                        value: feature.clone(),
                        base: url.clone(),
                    });
                }
            }
        }
        if items.len() > MAX_ASSETS {
            return Err(bounded("STAC item inventory exceeds budget"));
        }
        if let Some(links) = doc.get("links").and_then(Value::as_array) {
            for link in links {
                let rel = link.get("rel").and_then(Value::as_str).unwrap_or("");
                if rel != "next" && !(static_document && matches!(rel, "child" | "item")) {
                    continue;
                }
                let Some(next) = link
                    .get("href")
                    .and_then(Value::as_str)
                    .and_then(|href| join(&url, href))
                else {
                    note(&mut result, "STAC link has an invalid HTTP target");
                    continue;
                };
                let next_body = if link
                    .get("method")
                    .and_then(Value::as_str)
                    .is_some_and(|method| method.eq_ignore_ascii_case("POST"))
                {
                    let mut next = link.get("body").cloned().unwrap_or_else(|| json!({}));
                    if link.get("merge").and_then(Value::as_bool) == Some(true)
                        && let (Some(previous), Some(next)) = (
                            body.as_ref().and_then(Value::as_object),
                            next.as_object_mut(),
                        )
                    {
                        for (key, value) in previous {
                            next.entry(key.clone()).or_insert_with(|| value.clone());
                        }
                    }
                    Some(next)
                } else {
                    None
                };
                queue.push_back((next, next_body, rel == "next"));
            }
        }
    }
    let mut paired = pair_items(source, &items, ground)?;
    result.assets.append(&mut paired.assets);
    result.complete &= paired.complete;
    result.notes.append(&mut paired.notes);
    header_filter(result, area, session)
}

#[cfg(test)]
mod france_tests {
    use super::*;

    #[test]
    fn ign_only_uses_tiles_with_declared_classification() {
        let catalog = crate::engine::lidar::sources::SourceCatalog::parse(include_str!(
            "../../../../../../../resources/sources/lidar_sources.json"
        ))
        .unwrap();
        let source = catalog.source("france-ign-lidar-hd").unwrap();
        let feature = json!({
            "type":"Feature", "id":"tile", "collection":"lidarhd",
            "bbox":[2.34,48.85,2.36,48.87],
            "properties":{"proj:code":"EPSG:2154", "lidarhd:procede_classement":"IGN_AUTO_MANUEL"},
            "assets":{"data":{"href":"https://data.geopf.fr/tile.copc.laz", "type":"application/vnd.laszip+copc"}}
        });
        let item = Item {
            value: feature.clone(),
            base: "https://api.stac.teledetection.fr/search".into(),
        };
        let valid = pair_items(source, &[item], None).unwrap();
        assert!(valid.complete);
        assert_eq!(valid.assets.len(), 1);
        assert_eq!(valid.assets[0].kind, AssetKind::Copc);
        let mut unclassified = feature;
        unclassified["properties"]
            .as_object_mut()
            .unwrap()
            .remove("lidarhd:procede_classement");
        let invalid = pair_items(
            source,
            &[Item {
                value: unclassified,
                base: "https://api.stac.teledetection.fr/search".into(),
            }],
            None,
        )
        .unwrap();
        assert!(invalid.assets.is_empty());
        assert!(!invalid.complete);
    }

    #[test]
    #[ignore = "requires live INRAE STAC and IGN LiDAR COPC services"]
    fn live_ign_classified_copc_builds_paris_surface() {
        let catalog = crate::engine::lidar::sources::SourceCatalog::parse(include_str!(
            "../../../../../../../resources/sources/lidar_sources.json"
        ))
        .unwrap();
        let source = catalog.source("france-ign-lidar-hd").unwrap();
        let context = ReadContext {
            resolution_m: None,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: crate::engine::lidar::net::world_bounds(),
        };
        let area = [2.345, 48.855, 2.347, 48.857];
        let found = super::super::discover_in_catalog(source, &catalog, area, &context).unwrap();
        assert!(found.complete, "{:?}", found.notes);
        assert!(!found.assets.is_empty());
        let actual =
            crate::engine::lidar::surface::remote_points::asset_bounds(&found.assets[0], &context)
                .unwrap();
        assert!(intersects(Some(actual), area));
        let lon = (actual[0].max(area[0]) + actual[2].min(area[2])) / 2.;
        let lat = (actual[1].max(area[1]) + actual[3].min(area[3])) / 2.;
        let geometry = crate::engine::lidar::geometry::RequestGeometry {
            frame: crate::engine::lidar::geometry::LocalFrame::centered(lat, lon),
            rings: vec![vec![
                (-30., -30.),
                (30., -30.),
                (30., 30.),
                (-30., 30.),
                (-30., -30.),
            ]],
            crops: vec![(-30., 30., -30., 30.)],
        };
        let plan = crate::engine::lidar::surface::remote_points::plan_assets(
            &found.assets[0..1],
            &geometry,
            2.,
            &context,
        )
        .unwrap();
        let build = crate::engine::lidar::surface::remote_points::build_planned(
            &plan, &geometry, 2., &context,
        )
        .unwrap();
        assert!(build.report.accepted_points > 0, "{:#?}", build.report);
        assert!(
            build.pairs.iter().any(|pair| pair.has_classified_ground()),
            "sample has no classified ground returns"
        );
    }
}
