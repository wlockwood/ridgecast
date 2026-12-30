//! Google Earth package: coverage ground overlays, site placemarks and a legend.

use super::raster::{self, Canvas, Projection};
use super::{MapStyle, Scene, Shape};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use zip::write::SimpleFileOptions;

/// XML text, without the control characters XML 1.0 cannot carry.
fn escape(text: &str) -> String {
    text.chars()
        .filter(|&c| c >= ' ' || c == '\t' || c == '\n')
        .filter(|&c| !matches!(c, '\u{fffe}' | '\u{ffff}'))
        .collect::<String>()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn png(image: &image::RgbaImage) -> Result<Vec<u8>, String> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut bytes, image::ImageFormat::Png)
        .map_err(|error| format!("could not encode a KMZ image: {error}"))?;
    Ok(bytes.into_inner())
}

pub(super) fn write(scene: &Scene<'_>, style: &MapStyle, path: &Path) -> Result<(), String> {
    let extent = scene.extent;
    let overlay = |shapes: &[Shape<'_>], size| {
        let canvas = Canvas::new(extent, size, Projection::PlateCarree);
        let mut image = image::RgbaImage::new(canvas.width, canvas.height);
        raster::paint_shapes(&mut image, &canvas, extent, shapes);
        png(&image)
    };
    let alpha = (style.opacity * 255.0).round() as u8;
    let ground = |name: &str, file: &str, visible: u8| {
        format!(
            "<GroundOverlay><name>{}</name><visibility>{visible}</visibility>\
             <color>{alpha:02x}ffffff</color><Icon><href>{file}</href></Icon>\
             <LatLonBox><north>{}</north><south>{}</south><east>{}</east><west>{}</west>\
             </LatLonBox></GroundOverlay>\n",
            escape(name),
            extent.north,
            extent.south,
            extent.east,
            extent.west
        )
    };

    let mut kml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <kml xmlns=\"http://www.opengis.net/kml/2.2\"><Document>\n\
         <name>{}</name><description>{}</description>\n\
         <Style id=\"link\"><LineStyle><color>ffa03c1e</color><width>2</width></LineStyle></Style>\n",
        escape(&scene.title),
        escape(&scene.subtitle)
    );
    kml.push_str(&ground("Coverage", "files/coverage.png", 1));
    if !scene.layers.is_empty() {
        kml.push_str("<Folder><name>Coverage by site</name>\n");
        for (index, layer) in scene.layers.iter().enumerate() {
            let file = format!("files/site_{index}.png");
            kml.push_str(&ground(&layer.name, &file, 0));
        }
        kml.push_str("</Folder>\n");
    }
    kml.push_str("<Folder><name>Sites</name>\n");
    for site in scene.sites {
        let _ = writeln!(
            kml,
            "<Placemark><name>{}</name><Point><coordinates>{},{},0</coordinates></Point></Placemark>",
            escape(&site.name),
            site.lon,
            site.lat
        );
    }
    kml.push_str("</Folder>\n");
    if !scene.links.is_empty() {
        kml.push_str("<Folder><name>Links</name>\n");
        for [a, b] in scene.links {
            let _ = writeln!(
                kml,
                "<Placemark><styleUrl>#link</styleUrl><LineString><tessellate>1</tessellate>\
                 <coordinates>{},{},0 {},{},0</coordinates></LineString></Placemark>",
                a.1, a.0, b.1, b.0
            );
        }
        kml.push_str("</Folder>\n");
    }
    kml.push_str(
        "<ScreenOverlay><name>Legend</name><Icon><href>files/legend.png</href></Icon>\
         <overlayXY x=\"0\" y=\"0\" xunits=\"fraction\" yunits=\"fraction\"/>\
         <screenXY x=\"0.01\" y=\"0.05\" xunits=\"fraction\" yunits=\"fraction\"/>\
         </ScreenOverlay>\n</Document></kml>\n",
    );

    let failed = |error: &dyn std::fmt::Display| format!("could not write the KMZ: {error}");
    let file = std::fs::File::create(path).map_err(|error| failed(&error))?;
    let mut archive = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default();
    // Google Earth reads the first KML in the archive.
    let mut write_file = |name: &str, bytes: &[u8]| -> Result<(), String> {
        archive
            .start_file(name, options)
            .map_err(|error| failed(&error))?;
        archive.write_all(bytes).map_err(|error| failed(&error))
    };
    write_file("doc.kml", kml.as_bytes())?;
    write_file(
        "files/coverage.png",
        &overlay(&scene.shapes, style.long_side_px)?,
    )?;
    write_file(
        "files/legend.png",
        &png(&raster::legend_image(scene, 15.0, true)?)?,
    )?;
    for (index, layer) in scene.layers.iter().enumerate() {
        write_file(
            &format!("files/site_{index}.png"),
            &overlay(&layer.shapes, scene.layer_long_side_px)?,
        )?;
    }
    archive.finish().map_err(|error| failed(&error))?;
    Ok(())
}
