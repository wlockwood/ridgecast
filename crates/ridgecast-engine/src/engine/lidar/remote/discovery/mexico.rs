//! Bounded inventory of the 2019 NCALM Mexico DSM/DTM mosaic.
use super::*;

const BASE: &str = "https://opentopography.s3.sdsc.edu/raster/MX19_Inomata/";
const SURFACE: &str = "https://opentopography.s3.sdsc.edu/raster/MX19_Inomata/MX19_Inomata_hh.vrt";
const GROUND: &str = "https://opentopography.s3.sdsc.edu/raster/MX19_Inomata/MX19_Inomata_be.vrt";

#[derive(Clone)]
struct Tile {
    url: String,
    bounds: [f64; 4],
}

fn parse_manifest(xml: &str, layer: &str) -> SurfaceResult<Vec<Tile>> {
    // These fixed public manifests contain no external entities or nested VRTs.
    if xml.contains("<!") || !xml.contains("<VRTDataset ") || !xml.contains("EPSG\",\"32615") {
        return Err(failure(
            "Mexico VRT has unsupported XML or coordinate system",
        ));
    }
    let gt = regex::Regex::new(r"<GeoTransform>\s*([^<]+)</GeoTransform>")
        .map_err(|_| failure("invalid VRT parser"))?;
    let text = gt
        .captures(xml)
        .and_then(|c| c.get(1))
        .ok_or_else(|| failure("Mexico VRT lacks transform"))?
        .as_str();
    let v: Vec<f64> = text
        .split(',')
        .map(|n| n.trim().parse::<f64>())
        .collect::<Result<_, _>>()
        .map_err(|_| failure("invalid Mexico VRT transform"))?;
    if v.len() != 6
        || v.iter().any(|n| !n.is_finite())
        || v[1] != 0.5
        || v[2] != 0.
        || v[4] != 0.
        || v[5] != -0.5
    {
        return Err(failure("Mexico VRT has unexpected pixel grid"));
    }
    let blocks = regex::Regex::new(r"(?s)<ComplexSource>\s*(.*?)\s*</ComplexSource>")
        .map_err(|_| failure("invalid VRT parser"))?;
    let filename =
        regex::Regex::new(r#"<SourceFilename relativeToVRT="1">([^<]+)</SourceFilename>"#)
            .map_err(|_| failure("invalid VRT parser"))?;
    let rect = regex::Regex::new(
        r#"<DstRect xOff="([0-9]+)" yOff="([0-9]+)" xSize="([0-9]+)" ySize="([0-9]+)"\s*/>"#,
    )
    .map_err(|_| failure("invalid VRT parser"))?;
    let mut result = Vec::new();
    for c in blocks.captures_iter(xml) {
        let b = c
            .get(1)
            .ok_or_else(|| failure("invalid VRT source"))?
            .as_str();
        let name = filename
            .captures(b)
            .and_then(|c| c.get(1))
            .ok_or_else(|| failure("Mexico VRT source has no local filename"))?
            .as_str();
        let prefix = format!("MX19_Inomata_{layer}/");
        let leaf = name
            .strip_prefix(&prefix)
            .filter(|s| {
                s.ends_with(".tif")
                    && s.len() <= 80
                    && s.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.'))
            })
            .ok_or_else(|| failure("Mexico VRT source filename rejected"))?;
        let caps = rect
            .captures(b)
            .ok_or_else(|| failure("Mexico VRT source has no bounded rectangle"))?;
        let mut n = [0u32; 4];
        for (i, x) in n.iter_mut().enumerate() {
            *x = caps[i + 1]
                .parse()
                .map_err(|_| failure("invalid VRT rectangle"))?;
        }
        if n[2] == 0 || n[3] == 0 || n.iter().any(|x| *x > 1_000_000) {
            return Err(bounded("Mexico VRT rectangle exceeds limits"));
        }
        let x = v[0] + f64::from(n[0]) * v[1];
        let y = v[3] + f64::from(n[1]) * v[5];
        result.push(Tile {
            url: format!("{BASE}{prefix}{leaf}"),
            bounds: [x, y - f64::from(n[3]) * 0.5, x + f64::from(n[2]) * 0.5, y],
        });
        if result.len() > 128 {
            return Err(bounded("Mexico VRT contains too many tiles"));
        }
    }
    if result.is_empty() || result.len() != xml.matches("<ComplexSource>").count() {
        return Err(failure("Mexico VRT contains no valid source tiles"));
    }
    Ok(result)
}

fn pairs(
    surface: &str,
    ground: &str,
    source: &LidarSource,
    area: [f64; 4],
) -> SurfaceResult<Discovery> {
    let dsms = parse_manifest(surface, "hh")?;
    let dtms = parse_manifest(ground, "be")?;
    let transform = crate::engine::lidar::remote::crs::Transform::new(32615)?;
    let mut result = Discovery {
        complete: true,
        ..Default::default()
    };
    for dsm in &dsms {
        for dtm in &dtms {
            let b = [
                dsm.bounds[0].max(dtm.bounds[0]),
                dsm.bounds[1].max(dtm.bounds[1]),
                dsm.bounds[2].min(dtm.bounds[2]),
                dsm.bounds[3].min(dtm.bounds[3]),
            ];
            if b[0] >= b[2] || b[1] >= b[3] {
                continue;
            }
            let mut w = [
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ];
            for i in 0..=8 {
                let t = i as f64 / 8.;
                for (x, y) in [
                    (b[0] + t * (b[2] - b[0]), b[1]),
                    (b[0] + t * (b[2] - b[0]), b[3]),
                    (b[0], b[1] + t * (b[3] - b[1])),
                    (b[2], b[1] + t * (b[3] - b[1])),
                ] {
                    let (lon, lat) = transform.to_wgs84(x, y)?;
                    w = [w[0].min(lon), w[1].min(lat), w[2].max(lon), w[3].max(lat)];
                }
            }
            w = [w[0] - 0.0001, w[1] - 0.0001, w[2] + 0.0001, w[3] + 0.0001];
            if !intersects(Some(w), area) {
                continue;
            }
            let mut s = reference(source);
            s.url = dsm.url.clone();
            s.bbox = Some(w);
            let mut g = reference(source);
            g.url = dtm.url.clone();
            g.bbox = Some(w);
            let id = format!("mx19:{}:{}", dsm.url, dtm.url);
            result.assets.push(remote(
                id.clone(),
                id,
                AssetKind::AlignedRasterPair,
                s,
                Some(g),
                2019,
            ));
        }
    }
    check_assets(&result.assets)?;
    Ok(result)
}
pub(super) fn discover(
    source: &LidarSource,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let surface = session.text(SURFACE)?;
    let ground = session.text(GROUND)?;
    pairs(&surface, &ground, source, area)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn manifest(layer: &str, x: u32) -> String {
        format!(
            r#"<VRTDataset rasterXSize="100" rasterYSize="100"><SRS>AUTHORITY["EPSG","32615"]</SRS><GeoTransform>690000,0.5,0,1970000,0,-0.5</GeoTransform><VRTRasterBand><ComplexSource><SourceFilename relativeToVRT="1">MX19_Inomata_{layer}/tile.tif</SourceFilename><DstRect xOff="{x}" yOff="0" xSize="100" ySize="100" /></ComplexSource></VRTRasterBand></VRTDataset>"#
        )
    }
    #[test]
    fn mexico_vrt_validates_urls_rectangles_and_source_crs() {
        let t = parse_manifest(&manifest("hh", 0), "hh").unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].bounds, [690000., 1969950., 690050., 1970000.]);
        assert!(
            parse_manifest(
                &manifest("hh", 0).replace("tile.tif", "../secret.tif"),
                "hh"
            )
            .is_err()
        );
        assert!(parse_manifest(&manifest("hh", 0).replace("32615", "4326"), "hh").is_err());
        assert!(
            parse_manifest(
                &manifest("hh", 0).replace("0.5,0,1970000", "1.0,0,1970000"),
                "hh"
            )
            .is_err()
        );
    }
}
