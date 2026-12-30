//! PDOK AHN4 paired DSM/DTM tile inventories.
use super::*;

const GROUND_INDEX: &str = "https://service.pdok.nl/rws/actueel-hoogtebestand-nederland/atom/downloads/dtm_05m/kaartbladindex.json";

fn tiles(document: &Value, prefix: &str) -> SurfaceResult<HashMap<String, ([f64; 4], String)>> {
    if document
        .pointer("/crs/properties/name")
        .and_then(Value::as_str)
        != Some("urn:ogc:def:crs:EPSG::28992")
    {
        return Err(failure("PDOK index is not declared in EPSG:28992"));
    }
    let features = document
        .get("features")
        .and_then(Value::as_array)
        .ok_or_else(|| failure("PDOK index omitted features"))?;
    if features.len() > MAX_ASSETS {
        return Err(bounded("PDOK index exceeds tile budget"));
    }
    let mut result = HashMap::new();
    for feature in features {
        let p = feature
            .get("properties")
            .ok_or_else(|| failure("PDOK tile omitted properties"))?;
        let name = p
            .get("kaartbladNr")
            .and_then(Value::as_str)
            .and_then(|s| s.strip_prefix(prefix))
            .filter(|s| {
                !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_alphanumeric())
            })
            .ok_or_else(|| failure("PDOK tile has invalid sheet ID"))?;
        let url = p
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| failure("PDOK tile omitted URL"))?;
        let parsed = reqwest::Url::parse(url).map_err(|_| failure("Invalid PDOK tile URL"))?;
        let layer = if prefix == "R_" { "dsm_05m" } else { "dtm_05m" };
        if parsed.scheme() != "https"
            || parsed.host_str() != Some("service.pdok.nl")
            || parsed.path() != format!("/rws/ahn/atom/downloads/{layer}/{prefix}{name}.tif")
            || parsed.query().is_some()
        {
            return Err(failure("PDOK tile URL does not match the published sheet"));
        }
        let rings = feature
            .pointer("/geometry/coordinates/0")
            .and_then(Value::as_array)
            .ok_or_else(|| failure("PDOK tile omitted its geometry"))?;
        let mut bounds = [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ];
        for point in rings {
            let coords = point
                .as_array()
                .filter(|p| p.len() >= 2)
                .ok_or_else(|| failure("Invalid PDOK coordinate"))?;
            let (x, y) = (
                coords[0]
                    .as_f64()
                    .ok_or_else(|| failure("Invalid PDOK coordinate"))?,
                coords[1]
                    .as_f64()
                    .ok_or_else(|| failure("Invalid PDOK coordinate"))?,
            );
            if !x.is_finite() || !y.is_finite() {
                return Err(failure("Non-finite PDOK coordinate"));
            }
            bounds = [
                bounds[0].min(x),
                bounds[1].min(y),
                bounds[2].max(x),
                bounds[3].max(y),
            ];
        }
        if !bounds.iter().all(|v| v.is_finite()) || bounds[0] >= bounds[2] || bounds[1] >= bounds[3]
        {
            return Err(failure("Invalid PDOK tile bounds"));
        }
        if result
            .insert(name.to_string(), (bounds, url.to_string()))
            .is_some()
        {
            return Err(failure("Duplicate PDOK sheet"));
        }
    }
    Ok(result)
}

fn pairs(
    surface: &Value,
    ground: &Value,
    source: &LidarSource,
    area: [f64; 4],
) -> SurfaceResult<Discovery> {
    let surface = tiles(surface, "R_")?;
    let ground = tiles(ground, "M_")?;
    let transform = crate::engine::lidar::remote::crs::Transform::new(28992)?;
    let mut found = Discovery {
        complete: true,
        ..Default::default()
    };
    let mut sheets: Vec<_> = surface.into_iter().collect();
    sheets.sort_by(|a, b| a.0.cmp(&b.0));
    for (id, (b, url)) in sheets {
        let mut geographic = [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ];
        // Densify edges before applying a small conservative margin in degrees.
        for step in 0..=8 {
            let t = step as f64 / 8.;
            for (x, y) in [
                (b[0] + t * (b[2] - b[0]), b[1]),
                (b[0] + t * (b[2] - b[0]), b[3]),
                (b[0], b[1] + t * (b[3] - b[1])),
                (b[2], b[1] + t * (b[3] - b[1])),
            ] {
                let (lon, lat) = transform.to_wgs84(x, y)?;
                geographic = [
                    geographic[0].min(lon),
                    geographic[1].min(lat),
                    geographic[2].max(lon),
                    geographic[3].max(lat),
                ];
            }
        }
        geographic = [
            geographic[0] - 0.0001,
            geographic[1] - 0.0001,
            geographic[2] + 0.0001,
            geographic[3] + 0.0001,
        ];
        if !intersects(Some(geographic), area) {
            continue;
        }
        let Some((g, ground_url)) = ground.get(&id) else {
            note(
                &mut found,
                format!("PDOK sheet {id} has no paired ground tile"),
            );
            continue;
        };
        if *g != b {
            note(
                &mut found,
                format!("PDOK sheet {id} has mismatched ground bounds"),
            );
            continue;
        }
        let mut dsm = reference(source);
        dsm.url = url;
        dsm.bbox = Some(geographic);
        let mut dtm = reference(source);
        dtm.url = ground_url.clone();
        dtm.bbox = Some(geographic);
        found.assets.push(remote(
            format!("ahn4-{id}"),
            format!("ahn4-{id}"),
            AssetKind::RasterPair,
            dsm,
            Some(dtm),
            2022,
        ));
    }
    Ok(found)
}

pub(super) fn discover(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let surface = session.json(&source.discovery.url)?;
    let ground = session.json(GROUND_INDEX)?;
    pairs(&surface, &ground, source, area)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sheet(prefix: &str, layer: &str, east: f64) -> Value {
        json!({"type":"Feature", "properties": {"kaartbladNr":format!("{prefix}_01HZ2"), "url":format!("https://service.pdok.nl/rws/ahn/atom/downloads/{layer}/{prefix}_01HZ2.tif")}, "geometry":{"type":"Polygon", "coordinates":[[[155000.,463000.],[east,463000.],[east,469250.],[155000.,469250.],[155000.,463000.]]]}})
    }

    #[test]
    fn ahn_pairs_same_sheet_and_grid_and_rejects_mismatch() {
        let catalog = crate::engine::lidar::sources::SourceCatalog::parse(include_str!(
            "../../../../../../../resources/sources/lidar_sources.json"
        ))
        .unwrap();
        let source = catalog.source("netherlands-ahn-lidar").unwrap();
        let dsm = json!({"crs":{"properties":{"name":"urn:ogc:def:crs:EPSG::28992"}},"features":[sheet("R","dsm_05m",160000.)]});
        let dtm = json!({"crs":{"properties":{"name":"urn:ogc:def:crs:EPSG::28992"}},"features":[sheet("M","dtm_05m",160000.)]});
        let result = pairs(&dsm, &dtm, source, [3., 50., 8., 54.]).unwrap();
        assert!(result.complete);
        assert_eq!(result.assets.len(), 1);
        assert_eq!(result.assets[0].kind, AssetKind::RasterPair);
        assert_eq!(result.assets[0].surface.epsg, Some(28992));
        assert_eq!(
            result.assets[0]
                .ground
                .as_ref()
                .unwrap()
                .vertical_datum
                .as_deref(),
            Some("EPSG:5709")
        );
        let mismatch = json!({"crs":{"properties":{"name":"urn:ogc:def:crs:EPSG::28992"}},"features":[sheet("M","dtm_05m",160001.)]});
        let result = pairs(&dsm, &mismatch, source, [3., 50., 8., 54.]).unwrap();
        assert!(!result.complete);
        assert!(result.assets.is_empty());
    }

    #[test]
    #[ignore = "requires live PDOK LiDAR indexes and COGs"]
    fn live_ahn_pair_builds_amsterdam_crop() {
        use crate::engine::lidar::geometry::{LocalFrame, RequestGeometry};
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _restore = crate::engine::lidar::cache::TestRootRestore::replace(directory.path());
        let catalog = crate::engine::lidar::sources::SourceCatalog::parse(include_str!(
            "../../../../../../../resources/sources/lidar_sources.json"
        ))
        .unwrap();
        let source = catalog.source("netherlands-ahn-lidar").unwrap();
        let geometry = RequestGeometry {
            frame: LocalFrame::centered(52.3702, 4.8952),
            rings: vec![vec![(-8., -8.), (8., -8.), (8., 8.), (-8., 8.), (-8., -8.)]],
            crops: vec![(-8., 8., -8., 8.)],
        };
        let context = ReadContext {
            resolution_m: None,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: crate::engine::lidar::net::world_bounds(),
        };
        let found = super::super::discover_in_catalog(
            source,
            &catalog,
            [4.895, 52.370, 4.8954, 52.3704],
            &context,
        )
        .unwrap();
        assert!(found.complete);
        assert!(!found.assets.is_empty());
        let plan = crate::engine::lidar::remote::rasters::plan_assets(
            &found.assets[0..1],
            &geometry,
            2.,
            &context,
        )
        .unwrap();
        assert_eq!(plan.planning_failures(), 0);
        let crops = crate::engine::lidar::remote::rasters::build_planned(
            &plan,
            &found.assets[0],
            &geometry,
            2.,
            &context,
        )
        .unwrap();
        assert!(!crops.is_empty());
    }
}
