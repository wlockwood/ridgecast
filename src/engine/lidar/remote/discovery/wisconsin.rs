//! WisconsinView acquisition/county filtering and bounded spatial tile indexes.
//! Never enumerate statewide point files to locate a small corridor.
use super::*;
use std::io::{Cursor, Read};
const COUNTY_INDEX: &str = "https://services.arcgis.com/HRPe58bUyBqyyiCt/arcgis/rest/services/LiDAR_Data_Inventory_v2/FeatureServer/1";
const INDEX_BYTES: usize = 16 * 1024 * 1024;

fn list(
    base: &reqwest::Url,
    prefix: &str,
    delimiter: bool,
    session: &mut Session<'_>,
) -> SurfaceResult<(Vec<String>, Vec<String>)> {
    let mut token = None::<String>;
    let mut seen = HashSet::new();
    let mut keys = Vec::new();
    let mut folders = Vec::new();
    loop {
        let mut url = base.clone();
        let mut q = url.query_pairs_mut();
        q.append_pair("list-type", "2")
            .append_pair("max-keys", "1000")
            .append_pair("prefix", prefix);
        if delimiter {
            q.append_pair("delimiter", "/");
        }
        if let Some(token) = &token {
            q.append_pair("continuation-token", token);
        }
        drop(q);
        let body = session.text(url.as_str())?;
        if !body.contains("<ListBucketResult") {
            return Err(failure("WisconsinView returned no S3 inventory"));
        }
        for entry in body.split("<Contents>").skip(1) {
            if let Some(key) = indexes::tag(entry, "Key") {
                keys.push(key);
            }
        }
        for entry in body.split("<CommonPrefixes>").skip(1) {
            if let Some(prefix) = indexes::tag(entry, "Prefix") {
                folders.push(prefix);
            }
        }
        if keys.len() + folders.len() > 200_000 {
            return Err(bounded(
                "Wisconsin county inventory exceeds bounded allowance",
            ));
        }
        match indexes::tag(&body, "IsTruncated").as_deref() {
            Some("false") => return Ok((keys, folders)),
            Some("true") => {}
            _ => return Err(failure("Wisconsin inventory omitted completeness")),
        }
        let next = indexes::tag(&body, "NextContinuationToken")
            .ok_or_else(|| failure("Wisconsin inventory omitted continuation"))?;
        if !seen.insert(next.clone()) {
            return Err(failure("Wisconsin inventory continuation cycle"));
        }
        token = Some(next);
    }
}
fn object(base: &reqwest::Url, key: &str) -> SurfaceResult<String> {
    let mut url = base.clone();
    let mut segments = url
        .path_segments_mut()
        .map_err(|_| failure("Invalid Wisconsin bucket URL"))?;
    segments.pop_if_empty();
    for part in key.split('/') {
        segments.push(part);
    }
    drop(segments);
    Ok(url.to_string())
}
fn le32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().expect("checked index field"))
}
fn le64(b: &[u8], i: usize) -> f64 {
    f64::from_le_bytes(b[i..i + 8].try_into().expect("checked index field"))
}
fn root_name(wkt: &str) -> Option<&str> {
    wkt.split_once('"')?.1.split_once('"').map(|v| v.0)
}
fn index_epsg(prj: &str, path: &str) -> SurfaceResult<u32> {
    if let Some(code) = super::super::crs::wkt_epsg(prj)? {
        return Ok(code);
    }
    // Wisconsin delivery names explicitly include the EPSG code. Check its
    // coordinate-system name against the trusted definition before using it.
    for part in path.split(|c: char| !c.is_ascii_digit()) {
        if let Ok(code) = part.parse::<u16>()
            && let Some(def) = crs_definitions::from_code(code)
            && root_name(prj) == root_name(def.wkt)
        {
            return Ok(u32::from(code));
        }
    }
    Err(failure(
        "Wisconsin tile index has no verified horizontal CRS",
    ))
}
fn dbf_names(bytes: &[u8]) -> SurfaceResult<Vec<Option<String>>> {
    if bytes.len() < 33 {
        return Err(failure("Truncated tile-index DBF"));
    }
    let count = le32(bytes, 4) as usize;
    let header = u16::from_le_bytes([bytes[8], bytes[9]]) as usize;
    let row = u16::from_le_bytes([bytes[10], bytes[11]]) as usize;
    if count > 200_000
        || header < 33
        || header > bytes.len()
        || row == 0
        || bytes.get(header - 1) != Some(&13)
        || count
            .checked_mul(row)
            .and_then(|n| n.checked_add(header))
            .is_none_or(|n| n > bytes.len())
    {
        return Err(failure("Invalid tile-index DBF dimensions"));
    }
    let mut offset = 1;
    let mut field = None;
    for descriptor in bytes[32..header - 1].as_chunks::<32>().0 {
        let name = std::str::from_utf8(&descriptor[..11])
            .map_err(|_| failure("Invalid DBF field name"))?
            .trim_end_matches('\0')
            .to_ascii_lowercase();
        let width = usize::from(descriptor[16]);
        if [
            "name",
            "tile",
            "tile_name",
            "tilename",
            "filename",
            "tile_id",
        ]
        .contains(&name.as_str())
            && field.is_none()
        {
            field = Some((offset, width));
        }
        offset += width;
    }
    if offset > row {
        return Err(failure("DBF field widths exceed row"));
    }
    let (offset, width) =
        field.ok_or_else(|| failure("Wisconsin index has no bound tile-name field"))?;
    let mut names = Vec::with_capacity(count);
    for record in bytes[header..header + count * row].chunks_exact(row) {
        names.push(if record[0] == b'*' {
            None
        } else {
            Some(
                std::str::from_utf8(&record[offset..offset + width])
                    .map_err(|_| failure("Non-UTF8 tile name"))?
                    .trim()
                    .to_owned(),
            )
        });
    }
    Ok(names)
}
fn spatial_names(
    shp: &[u8],
    names: Vec<Option<String>>,
    epsg: u32,
    area: [f64; 4],
    ctx: &ReadContext,
) -> SurfaceResult<Vec<(String, [f64; 4])>> {
    if shp.len() < 100
        || le32(shp, 28) != 1000
        || u32::from_be_bytes(shp[0..4].try_into().expect("checked header")) != 9994
        || (u32::from_be_bytes(shp[24..28].try_into().expect("checked header")) as usize)
            .checked_mul(2)
            != Some(shp.len())
    {
        return Err(failure("Invalid tile-index shapefile header"));
    }
    let transform = super::super::crs::Transform::new(epsg)?;
    let mut cursor = 100usize;
    let mut result = Vec::new();
    for (ordinal, name) in names.into_iter().enumerate() {
        ctx.check()?;
        let header = shp
            .get(cursor..cursor + 8)
            .ok_or_else(|| failure("Truncated shape record"))?;
        if u32::from_be_bytes(header[..4].try_into().expect("checked record")) as usize
            != ordinal + 1
        {
            return Err(failure("Nonsequential shape records"));
        }
        let length = (u32::from_be_bytes(header[4..8].try_into().expect("checked record"))
            as usize)
            .checked_mul(2)
            .ok_or_else(|| bounded("Shape length overflow"))?;
        cursor += 8;
        let record = shp
            .get(
                cursor
                    ..cursor
                        .checked_add(length)
                        .ok_or_else(|| bounded("Shape length overflow"))?,
            )
            .ok_or_else(|| failure("Truncated shape bounds"))?;
        cursor += length;
        if record.len() < 4 {
            return Err(failure("Missing shape type"));
        }
        match le32(record, 0) {
            0 => continue,
            5 | 15 | 25 => {}
            _ => return Err(failure("Tile index must contain polygon bounds")),
        }
        if record.len() < 44 {
            return Err(failure("Truncated shape extent"));
        }
        let parts = le32(record, 36) as usize;
        let points = le32(record, 40) as usize;
        if parts == 0
            || parts > points
            || points < 4
            || parts
                .checked_mul(4)
                .and_then(|n| points.checked_mul(16).and_then(|p| n.checked_add(p)))
                .and_then(|n| n.checked_add(44))
                .is_none_or(|n| n > record.len())
        {
            return Err(failure("Invalid polygon index dimensions"));
        }
        let native = [
            le64(record, 4),
            le64(record, 12),
            le64(record, 20),
            le64(record, 28),
        ];
        if native.iter().any(|n| !n.is_finite()) || native[0] > native[2] || native[1] > native[3] {
            return Err(failure("Invalid shape extent"));
        }
        let mut bounds = [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ];
        for i in 0..=8 {
            let t = i as f64 / 8.;
            for (x, y) in [
                (native[0] + (native[2] - native[0]) * t, native[1]),
                (native[0] + (native[2] - native[0]) * t, native[3]),
                (native[0], native[1] + (native[3] - native[1]) * t),
                (native[2], native[1] + (native[3] - native[1]) * t),
            ] {
                let (lon, lat) = transform.to_wgs84(x, y)?;
                bounds[0] = bounds[0].min(lon);
                bounds[1] = bounds[1].min(lat);
                bounds[2] = bounds[2].max(lon);
                bounds[3] = bounds[3].max(lat);
            }
        }
        if intersects(Some(bounds), area)
            && let Some(name) = name
            && !name.is_empty()
        {
            result.push((name, bounds));
        }
    }
    if cursor != shp.len() {
        return Err(failure("Shape/DBF record counts differ"));
    }
    Ok(result)
}
fn index_names(
    url: &str,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Vec<(String, [f64; 4])>> {
    session.request()?;
    let mut reader = io::HttpRangeReader::open(&AssetSpec::new(url), session.context)?;
    if reader.len() > INDEX_BYTES as u64 {
        return Err(bounded("Wisconsin index archive exceeds encoded limit"));
    }
    crate::engine::lidar::surface::memory::admit_bytes(3 * INDEX_BYTES as u64)?;
    let mut bytes = Vec::new();
    reader
        .by_ref()
        .take(INDEX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| failure("Could not read Wisconsin index archive"))?;
    session.count(bytes.len())?;
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| failure("Invalid tile-index ZIP"))?;
    if archive.len() > 64 {
        return Err(bounded("Tile-index ZIP member limit exceeded"));
    }
    let mut parts = HashMap::new();
    let mut expanded = 0usize;
    for i in 0..archive.len() {
        session.context.check()?;
        let mut member = archive
            .by_index(i)
            .map_err(|_| failure("Invalid tile-index ZIP member"))?;
        let name = member.name().to_ascii_lowercase();
        let Some(extension) = name.rsplit_once('.').map(|p| p.1) else {
            continue;
        };
        if !["shp", "dbf", "prj"].contains(&extension) {
            continue;
        }
        if member.size() > INDEX_BYTES as u64 {
            return Err(bounded("Expanded tile-index member exceeds bound"));
        }
        expanded = expanded
            .checked_add(member.size() as usize)
            .ok_or_else(|| bounded("Index size overflow"))?;
        if expanded > 2 * INDEX_BYTES || parts.contains_key(extension) {
            return Err(failure("Ambiguous or oversized tile-index package"));
        }
        crate::engine::lidar::surface::memory::admit_bytes((expanded + INDEX_BYTES) as u64)?;
        let mut data = Vec::new();
        member
            .by_ref()
            .take(INDEX_BYTES as u64 + 1)
            .read_to_end(&mut data)
            .map_err(|_| failure("Invalid tile-index ZIP contents"))?;
        if data.len() > INDEX_BYTES {
            return Err(bounded("Expanded index exceeds bound"));
        }
        session.count(data.len())?;
        parts.insert(extension.to_owned(), data);
    }
    let prj = std::str::from_utf8(
        parts
            .get("prj")
            .ok_or_else(|| failure("Missing index PRJ"))?,
    )
    .map_err(|_| failure("Invalid index PRJ"))?;
    let epsg = index_epsg(prj, url)?;
    spatial_names(
        parts
            .get("shp")
            .ok_or_else(|| failure("Missing index SHP"))?,
        dbf_names(
            parts
                .get("dbf")
                .ok_or_else(|| failure("Missing index DBF"))?,
        )?,
        epsg,
        area,
        session.context,
    )
}
fn filename_matches(key: &str, tile: &str) -> bool {
    let filename = key.rsplit('/').next().unwrap_or(key).to_ascii_lowercase();
    let tile = tile
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(tile)
        .to_ascii_lowercase();
    let tile = tile
        .strip_suffix(".las")
        .or_else(|| tile.strip_suffix(".laz"))
        .unwrap_or(&tile);
    filename
        .strip_suffix(".las")
        .or_else(|| filename.strip_suffix(".laz"))
        .is_some_and(|stem| {
            stem == tile
                || stem
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|part| part == tile)
        })
}
pub(super) fn discover(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let (counties, complete) = indexes::query_features(COUNTY_INDEX, area, session)?;
    let base =
        reqwest::Url::parse("https://web.s3.wisc.edu/wsco-wisconsinview").expect("constant bucket");
    let mut result = Discovery {
        complete,
        ..Default::default()
    };
    for county in counties {
        session.context.check()?;
        let Some(county) = property(&county, "county").and_then(Value::as_str) else {
            note(&mut result, "Wisconsin acquisition lacks county binding");
            continue;
        };
        if county.len() > 100
            || !county
                .chars()
                .all(|c| c.is_ascii_alphabetic() || c == ' ' || c == '_' || c == '.')
        {
            return Err(failure("Invalid Wisconsin county identifier"));
        }
        let prefix = format!("lidar/{}/", county.replace('.', "").replace(' ', "_"));
        let (_, mut projects) = list(&base, &prefix, true, session)?;
        projects.sort_by_key(|project| {
            std::cmp::Reverse(
                project
                    .split(|c: char| !c.is_ascii_digit())
                    .filter_map(|s| s.parse::<u16>().ok())
                    .filter(|y| (1900..=2100).contains(y))
                    .max()
                    .unwrap_or(0),
            )
        });
        for project in projects {
            if !project.to_ascii_lowercase().contains("delivery") {
                continue;
            }
            let (_, folders) = list(&base, &project, true, session)?;
            let indexes: Vec<_> = folders
                .iter()
                .filter(|p| p.to_ascii_lowercase().contains("index"))
                .collect();
            let points: Vec<_> = folders
                .iter()
                .filter(|p| {
                    let p = p.to_ascii_lowercase();
                    p.contains("las/") || p.contains("laz/") || p.contains("point")
                })
                .collect();
            if indexes.is_empty() || points.is_empty() {
                note(
                    &mut result,
                    format!(
                        "Wisconsin delivery {project} has no bound spatial index and point folder"
                    ),
                );
                continue;
            }
            let mut selected = Vec::new();
            for folder in indexes {
                for key in list(&base, folder, false, session)?.0 {
                    if key.to_ascii_lowercase().ends_with(".zip") {
                        match index_names(&object(&base, &key)?, area, session) {
                            Ok(names) => selected.extend(names),
                            Err(error) if crate::engine::lidar::report::fatal(&error) => {
                                return Err(error);
                            }
                            Err(error) => {
                                note(&mut result, format!("Wisconsin index {key}: {error}"))
                            }
                        }
                    }
                }
            }
            if selected.is_empty() {
                continue;
            }
            for folder in points {
                for key in list(&base, folder, false, session)?.0 {
                    if let Some((_, bbox)) = selected
                        .iter()
                        .find(|(name, _)| filename_matches(&key, name))
                    {
                        let mut spec = reference(source);
                        spec.url = object(&base, &key)?;
                        spec.bbox = Some(*bbox);
                        let year = project
                            .split(|c: char| !c.is_ascii_digit())
                            .filter_map(|s| s.parse::<u16>().ok())
                            .filter(|y| (1900..=2100).contains(y))
                            .max()
                            .unwrap_or(0);
                        result.assets.push(remote(
                            key.clone(),
                            project.clone(),
                            AssetKind::Las,
                            spec,
                            None,
                            year,
                        ));
                    }
                }
            }
            check_assets(&result.assets)?;
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, atomic::AtomicBool};
    fn dbf(names: &[&str]) -> Vec<u8> {
        let row = 17;
        let header = 65;
        let mut b = vec![0; header + row * names.len()];
        b[0] = 3;
        b[4..8].copy_from_slice(&(names.len() as u32).to_le_bytes());
        b[8..10].copy_from_slice(&(header as u16).to_le_bytes());
        b[10..12].copy_from_slice(&(row as u16).to_le_bytes());
        b[32..36].copy_from_slice(b"Name");
        b[43] = b'C';
        b[48] = 16;
        b[64] = 13;
        for (i, name) in names.iter().enumerate() {
            let n = header + i * row;
            b[n..n + row].fill(b' ');
            b[n + 1..n + 1 + name.len()].copy_from_slice(name.as_bytes());
        }
        b
    }
    fn shapes(bounds: &[[f64; 4]]) -> Vec<u8> {
        let mut b = vec![0; 100];
        b[..4].copy_from_slice(&9994u32.to_be_bytes());
        b[28..32].copy_from_slice(&1000u32.to_le_bytes());
        for (i, extent) in bounds.iter().enumerate() {
            b.extend_from_slice(&(i as u32 + 1).to_be_bytes());
            b.extend_from_slice(&64u32.to_be_bytes());
            b.extend_from_slice(&5u32.to_le_bytes());
            for n in extent {
                b.extend_from_slice(&n.to_le_bytes());
            }
            b.extend_from_slice(&1u32.to_le_bytes());
            b.extend_from_slice(&5u32.to_le_bytes());
            b.extend_from_slice(&0u32.to_le_bytes());
            for (x, y) in [
                (extent[0], extent[1]),
                (extent[2], extent[1]),
                (extent[2], extent[3]),
                (extent[0], extent[3]),
                (extent[0], extent[1]),
            ] {
                b.extend_from_slice(&x.to_le_bytes());
                b.extend_from_slice(&y.to_le_bytes());
            }
        }
        let words = (b.len() / 2) as u32;
        b[24..28].copy_from_slice(&words.to_be_bytes());
        b
    }
    fn context() -> ReadContext {
        ReadContext {
            cancel: Arc::new(AtomicBool::new(false)),
            generation: crate::engine::download_tracker::current_download_generation(),
            bounds: crate::engine::terrain::RasterBounds {
                west: 1.,
                south: 2.,
                east: 1.1,
                north: 2.1,
            },
        }
    }
    #[test]
    fn indexed_tiles_use_actual_polygon_bounds_and_exact_filename_tokens() {
        let b = dbf(&["inside", "outside"]);
        let names = dbf_names(&b).unwrap();
        let selected = spatial_names(
            &shapes(&[[1., 2., 1.1, 2.1], [9., 10., 9.1, 10.1]]),
            names,
            4326,
            [1.01, 2.01, 1.02, 2.02],
            &context(),
        )
        .unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].0, "inside");
        assert!(
            selected[0]
                .1
                .iter()
                .zip([1., 2., 1.1, 2.1])
                .all(|(a, b)| (a - b).abs() < 1e-12)
        );
        assert!(filename_matches("folder/USGS_LPC_729562_LAS.laz", "729562"));
        assert!(!filename_matches(
            "folder/USGS_LPC_1729562_LAS.laz",
            "729562"
        ));
        assert!(!filename_matches("folder/729562_dem.tif", "729562"));
    }
    #[test]
    fn malformed_index_lengths_and_mismatched_records_are_refused() {
        let mut b = dbf(&["tile"]);
        b[8..10].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(dbf_names(&b).is_err());
        let shape = shapes(&[[1., 2., 1.1, 2.1]]);
        assert!(spatial_names(&shape, vec![], 4326, [1., 2., 1.1, 2.1], &context()).is_err());
        assert!(
            spatial_names(
                &shape[..shape.len() - 1],
                vec![Some("tile".into())],
                4326,
                [1., 2., 1.1, 2.1],
                &context()
            )
            .is_err()
        );
    }
    #[test]
    fn delivery_epsg_requires_matching_projection_name() {
        let definition = crs_definitions::from_code(7599).unwrap();
        let name = root_name(definition.wkt).unwrap();
        let prj = format!("PROJCS[\"{name}\"]");
        assert_eq!(
            index_epsg(&prj, "WI_5County_B24_7599_EI.zip").unwrap(),
            7599
        );
        assert!(index_epsg("PROJCS[\"different\"]", "WI_5County_B24_7599_EI.zip").is_err());
    }
    #[test]
    #[ignore = "bounded live Wisconsin provider inventory check; requires network"]
    fn live_wisconsin_spatial_inventory() {
        let _lock = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _root = crate::engine::lidar::cache::TestRootRestore::replace(directory.path());
        crate::engine::lidar::sources::ensure_loaded_on_worker();
        let snapshot = crate::engine::lidar::sources::snapshot();
        let source = snapshot.catalog.source("wi-wisconsinview").unwrap();
        let mut ctx = context();
        ctx.bounds = crate::engine::terrain::RasterBounds {
            west: -89.4101,
            south: 43.0701,
            east: -89.4099,
            north: 43.0703,
        };
        let result = discover(
            source,
            [-89.4101, 43.0701, -89.4099, 43.0703],
            &mut Session::new(&ctx),
        )
        .unwrap();
        println!(
            "Wisconsin selected {} tile assets; complete={}; notes={:?}",
            result.assets.len(),
            result.complete,
            result.notes
        );
        assert!(!result.assets.is_empty());
        assert!(result.assets.iter().all(|a| a.bbox.is_some()));
    }
}
