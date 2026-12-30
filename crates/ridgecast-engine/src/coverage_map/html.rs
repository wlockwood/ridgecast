//! A single web page with a pannable map, switchable coverage layers and site names.
//!
//! The map library and coverage images travel inside the file. Only the optional
//! street basemap is fetched when it is opened.

use super::raster::{self, Canvas, Projection};
use super::{MapStyle, Scene, Shape};
use crate::basemap::BaseMap;
use base64::Engine as _;
use std::io::Write as _;
use std::path::Path;

// The desktop web map vendors MapLibre; share those bytes rather than copy them.
const MAPLIBRE_JS: &str =
    include_str!("../../../../src/app/web_map_export/viewer/vendor/maplibre-5.24.0/maplibre-gl.js");
const MAPLIBRE_CSS: &str = include_str!(
    "../../../../src/app/web_map_export/viewer/vendor/maplibre-5.24.0/maplibre-gl.css"
);
const MAPLIBRE_LICENSE: &str =
    include_str!("../../../../src/app/web_map_export/viewer/vendor/maplibre-5.24.0/LICENSE.txt");
const VIEWER_JS: &str = include_str!("viewer.js");
const VIEWER_CSS: &str = include_str!("viewer.css");

/// Keeps user text inert inside a `<script>` element.
fn script_json(value: &serde_json::Value) -> String {
    value
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub(super) fn write(scene: &Scene<'_>, style: &MapStyle, path: &Path) -> Result<(), String> {
    let extent = scene.extent;
    // Browsers limit texture sizes, commonly to 4096.
    let overlay =
        |name: &str, shapes: &[Shape<'_>], size: u32| -> Result<serde_json::Value, String> {
            let canvas = Canvas::new(extent, size.min(4096), Projection::Mercator);
            let mut image = image::RgbaImage::new(canvas.width, canvas.height);
            raster::paint_shapes(&mut image, &canvas, extent, shapes);
            let mut png = std::io::Cursor::new(Vec::new());
            image
                .write_to(&mut png, image::ImageFormat::Png)
                .map_err(|error| format!("could not encode a web map layer: {error}"))?;
            Ok(serde_json::json!({
                "name": name,
                "url": format!(
                    "data:image/png;base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(png.into_inner())
                ),
            }))
        };
    let legend = |entries: &[super::LegendEntry]| {
        entries.iter().map(|entry| serde_json::json!({
            "label": entry.label,
            "color": format!("#{:02x}{:02x}{:02x}", entry.rgb[0], entry.rgb[1], entry.rgb[2]),
        })).collect::<Vec<_>>()
    };
    let data = serde_json::json!({
        "subtitle": scene.subtitle,
        "bounds": [[extent.west, extent.south], [extent.east, extent.north]],
        "corners": [
            [extent.west, extent.north],
            [extent.east, extent.north],
            [extent.east, extent.south],
            [extent.west, extent.south],
        ],
        "opacity": style.opacity,
        "basemap": !style.offline && style.basemap != BaseMap::None,
        "sites": scene.sites.iter().map(|site| serde_json::json!({
            "name": site.name, "lat": site.lat, "lon": site.lon,
        })).collect::<Vec<_>>(),
        "links": scene.links.iter().map(|[a, b]| [[a.1, a.0], [b.1, b.0]]).collect::<Vec<_>>(),
        "legend": legend(&scene.legend),
        "siteLegend": legend(&scene.site_legend),
    });
    let title = escape(&scene.title);
    let failed = |error: std::io::Error| format!("could not write the web map: {error}");
    let mut file = std::io::BufWriter::new(std::fs::File::create(path).map_err(failed)?);
    write!(
        file,
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"referrer\" content=\"no-referrer\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
         script-src 'unsafe-inline'; style-src 'unsafe-inline'; worker-src blob:; \
         child-src blob:; img-src data: blob: https://tiles.openfreemap.org; \
         connect-src data: https://tiles.openfreemap.org; base-uri 'none'; form-action 'none'\">\n\
         <title>{title}</title>\n<style>\n{MAPLIBRE_CSS}\n{VIEWER_CSS}</style>\n</head>\n<body>\n\
         <div id=\"map\"></div>\n<div id=\"panel\"><h1>{title}</h1></div>\n\
         <!--\nMapLibre GL JS 5.24.0\n{MAPLIBRE_LICENSE}\n-->\n<script>\n{MAPLIBRE_JS}\n</script>\n\
         <script>\nconst DATA = {data};\nDATA.layers = [\n",
        data = script_json(&data),
    )
    .map_err(failed)?;
    let layers = std::iter::once(("Combined coverage", scene.shapes.as_slice())).chain(
        scene
            .layers
            .iter()
            .map(|layer| (layer.name.as_str(), layer.shapes.as_slice())),
    );
    for (index, (name, shapes)) in layers.enumerate() {
        if index != 0 {
            writeln!(file, ",").map_err(failed)?;
        }
        let size = if index == 0 {
            style.long_side_px
        } else {
            scene.layer_long_side_px
        };
        write!(file, "{}", script_json(&overlay(name, shapes, size)?)).map_err(failed)?;
    }
    write!(file, "];\n{VIEWER_JS}</script>\n</body>\n</html>\n")
        .and_then(|()| file.flush())
        .map_err(failed)
}
