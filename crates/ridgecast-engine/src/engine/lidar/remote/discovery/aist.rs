//! AIST 3DDB search for selected Japanese public aerial LiDAR datasets.
use super::*;

const TOKYO_DATASET: &str = "tokyopc-23ku-2024";
const NAGASAKI_DATASET: &str = "opennagasaki.nerc.or.jp";
const HYOGO_DATASET: &str = "web.pref.hyogo.lg.jp/kk26/hyogo-geo.html";

fn features(document: &Value, source: &LidarSource, area: [f64; 4]) -> SurfaceResult<Discovery> {
    let (dataset, acquisition, year) = match source.id.as_str() {
        "japan-tokyo-aist-copc" => (TOKYO_DATASET, "tokyo-2024", 2024),
        "japan-nagasaki-lidar" => (NAGASAKI_DATASET, "nagasaki", 0),
        "japan-hyogo-aist-copc" => (HYOGO_DATASET, "hyogo", 0),
        _ => return Err(failure("Unregistered AIST dataset")),
    };
    let records = document
        .get("features")
        .and_then(Value::as_array)
        .ok_or_else(|| failure("AIST 3DDB search omitted its feature list"))?;
    if records.len() > MAX_ASSETS {
        return Err(bounded("AIST search exceeds feature budget"));
    }
    let all = document.pointer("/properties/all").and_then(Value::as_u64);
    let count = document.pointer("/properties/num").and_then(Value::as_u64);
    let mut result = Discovery {
        complete: all
            .zip(count)
            .is_some_and(|(a, n)| a == n && n == records.len() as u64),
        ..Default::default()
    };
    for item in records {
        let Some(p) = item.get("properties") else {
            result.complete = false;
            continue;
        };
        if p.get("downloadable").and_then(Value::as_bool) != Some(true)
            || !p
                .get("description")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains(dataset))
            || p.get("license").and_then(Value::as_str) != Some("CC BY 4.0")
        {
            continue;
        }
        // The AIST index also contains DEM-only and DSM-only point grids for
        // Hyogo. Those must not be interpreted as original surface returns.
        if source.id == "japan-hyogo-aist-copc"
            && !p
                .get("title")
                .and_then(Value::as_str)
                .is_some_and(|title| title.starts_with("las_"))
        {
            continue;
        }
        let Some(id) = p.get("reg_id").and_then(Value::as_u64) else {
            result.complete = false;
            continue;
        };
        let Some(geometries) = item.get("geometries").and_then(Value::as_array) else {
            result.complete = false;
            continue;
        };
        let bounds: Vec<_> = geometries.iter().filter_map(geometry_bbox).collect();
        if bounds.len() != geometries.len() || bounds.is_empty() {
            result.complete = false;
            continue;
        }
        let Some(bbox) = bounds.into_iter().reduce(|a, b| {
            [
                a[0].min(b[0]),
                a[1].min(b[1]),
                a[2].max(b[2]),
                a[3].max(b[3]),
            ]
        }) else {
            result.complete = false;
            continue;
        };
        if !intersects(Some(bbox), area) {
            continue;
        }
        let Some(link) = p
            .get("external_links")
            .and_then(Value::as_array)
            .and_then(|links| {
                links
                    .iter()
                    .find(|v| v.get("external_link_type").and_then(Value::as_str) == Some("copc"))
            })
            .and_then(|v| v.get("external_link"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let Ok(url) = reqwest::Url::parse(link) else {
            result.complete = false;
            continue;
        };
        if url.scheme() != "https"
            || !matches!(
                url.host_str(),
                Some("gsrt.digiarc.aist.go.jp" | "gsvrg.ipri.aist.go.jp")
            )
            || url.path() != format!("/3ddb-pds/copc/{id}.copc.laz")
            || url.query().is_some()
        {
            result.complete = false;
            continue;
        }
        let mut asset = reference(source);
        // AIST's former host redirects to its current host. Bind the
        // canonical host directly so range reads do not depend on redirects.
        asset.url = format!("https://gsvrg.ipri.aist.go.jp/3ddb-pds/copc/{id}.copc.laz");
        asset.bbox = Some(bbox);
        result.assets.push(remote(
            format!("{acquisition}-{id}"),
            format!("{acquisition}-{id}"),
            AssetKind::Copc,
            asset,
            None,
            year,
        ));
    }
    Ok(result)
}

pub(super) fn discover(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let [west, south, east, north] = area;
    let wkt = format!(
        "POLYGON(({west} {south},{east} {south},{east} {north},{west} {north},{west} {south}))"
    );
    let mut url =
        reqwest::Url::parse(&source.discovery.url).map_err(|_| failure("Invalid AIST API URL"))?;
    url.query_pairs_mut().append_pair("area", &wkt);
    let document = session.json(url.as_str())?;
    features(&document, source, area)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_published_tokyo_copc_and_preserves_spatial_bounds() {
        let catalog = crate::engine::lidar::sources::SourceCatalog::parse(include_str!(
            "../../../../../../../resources/sources/lidar_sources.json"
        ))
        .unwrap();
        let source = catalog.source("japan-tokyo-aist-copc").unwrap();
        let item = json!({
            "type":"GeometryCollection",
            "geometries":[{"type":"Polygon","coordinates":[[[139.69,35.68],[139.70,35.68],[139.70,35.69],[139.69,35.69],[139.69,35.68]]]}],
            "properties": {"reg_id":112693,"downloadable":true,"description":"https://www.geospatial.jp/ckan/dataset/tokyopc-23ku-2024", "license":"CC BY 4.0", "external_links":[{"external_link_type":"copc", "external_link":"https://gsrt.digiarc.aist.go.jp/3ddb-pds/copc/112693.copc.laz"}]}
        });
        let mut bad = item.clone();
        bad["properties"]["license"] = json!("restricted");
        let doc = json!({"properties":{"all":2,"num":2}, "features":[item, bad]});
        let result = features(&doc, source, [139.69, 35.68, 139.70, 35.69]).unwrap();
        assert!(result.complete);
        assert_eq!(result.assets.len(), 1);
        let asset = &result.assets[0];
        assert_eq!(asset.kind, AssetKind::Copc);
        assert_eq!(asset.bbox, Some([139.69, 35.68, 139.70, 35.69]));
        assert!(
            asset
                .surface
                .url
                .starts_with("https://gsvrg.ipri.aist.go.jp/")
        );
        assert_eq!(asset.surface.epsg, Some(6677));
        assert_eq!(asset.surface.vertical_scale_m, Some(1.0));
        assert!(crate::engine::lidar::remote::crs::Transform::new(6677).is_ok());
        let mut incomplete = doc.clone();
        incomplete["properties"]["all"] = json!(3);
        assert!(
            !features(&incomplete, source, [139.69, 35.68, 139.70, 35.69])
                .unwrap()
                .complete
        );
    }

    #[test]
    #[ignore = "requires live AIST 3DDB service"]
    fn live_tokyo_index_returns_classified_copc() {
        let catalog = crate::engine::lidar::sources::SourceCatalog::parse(include_str!(
            "../../../../../../../resources/sources/lidar_sources.json"
        ))
        .unwrap();
        let source = catalog.source("japan-tokyo-aist-copc").unwrap();
        let context = ReadContext {
            resolution_m: None,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: crate::engine::lidar::net::world_bounds(),
        };
        let area = [139.691, 35.688, 139.692, 35.689];
        let found = super::super::discover_in_catalog(source, &catalog, area, &context).unwrap();
        assert!(found.complete);
        assert!(!found.assets.is_empty());
        assert!(found.assets.iter().all(|item| item.kind == AssetKind::Copc));
        let actual =
            crate::engine::lidar::surface::remote_points::asset_bounds(&found.assets[0], &context)
                .unwrap();
        assert!(
            intersects(Some(actual), area),
            "COPC bounds {actual:?} do not intersect query {area:?}"
        );
        let (lon, lat) = (
            (actual[0].max(area[0]) + actual[2].min(area[2])) / 2.0,
            (actual[1].max(area[1]) + actual[3].min(area[3])) / 2.0,
        );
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

    #[test]
    #[ignore = "requires live AIST 3DDB service"]
    fn live_nagasaki_copc_builds_a_small_surface() {
        let catalog = crate::engine::lidar::sources::SourceCatalog::parse(include_str!(
            "../../../../../../../resources/sources/lidar_sources.json"
        ))
        .unwrap();
        let source = catalog.source("japan-nagasaki-lidar").unwrap();
        let context = ReadContext {
            resolution_m: None,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: crate::engine::lidar::net::world_bounds(),
        };
        let area = [129.860, 32.740, 129.870, 32.750];
        let found = super::super::discover_in_catalog(source, &catalog, area, &context).unwrap();
        assert!(found.complete);
        assert!(!found.assets.is_empty());
        let actual =
            crate::engine::lidar::surface::remote_points::asset_bounds(&found.assets[0], &context)
                .unwrap();
        assert!(intersects(Some(actual), area));
        let lon = (actual[0].max(area[0]) + actual[2].min(area[2])) / 2.0;
        let lat = (actual[1].max(area[1]) + actual[3].min(area[3])) / 2.0;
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

    #[test]
    #[ignore = "requires live AIST 3DDB service"]
    fn live_hyogo_copc_has_classified_ground() {
        let catalog = crate::engine::lidar::sources::SourceCatalog::parse(include_str!(
            "../../../../../../../resources/sources/lidar_sources.json"
        ))
        .unwrap();
        let source = catalog.source("japan-hyogo-aist-copc").unwrap();
        let context = ReadContext {
            resolution_m: None,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: crate::engine::lidar::net::world_bounds(),
        };
        let area = [134.680, 34.830, 134.685, 34.835];
        let found = super::super::discover_in_catalog(source, &catalog, area, &context).unwrap();
        assert!(found.complete);
        assert!(!found.assets.is_empty());
        let actual =
            crate::engine::lidar::surface::remote_points::asset_bounds(&found.assets[0], &context)
                .unwrap();
        assert!(intersects(Some(actual), area));
        let lon = (actual[0].max(area[0]) + actual[2].min(area[2])) / 2.0;
        let lat = (actual[1].max(area[1]) + actual[3].min(area[3])) / 2.0;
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
