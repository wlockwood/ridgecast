//! Single-file interactive map. All user strings pass through JSON and the script-data boundary.

use std::io::{self, Write};

use base64::engine::general_purpose::STANDARD;
use base64::write::EncoderWriter;
use serde::Serialize;

use crate::export_job::ExportControl;

use super::aggregate::AggregateMapV1;
use super::coverage::CoverageImage;
use super::google_static::GoogleStaticPreview;
use super::model::{PairKey, WebMapModel};
use super::profile::WebProfileStatus;

const HEAD: &str = include_str!("viewer/head.html");
const BODY: &str = include_str!("viewer/body.html");
const CSS: &str = include_str!("viewer/viewer.css");
const MAP_CODE: &str = include_str!("viewer/map.js");
const GOOGLE_CODE: &str = include_str!("viewer/google-static.js");
const PROFILE_CODE: &str = include_str!("viewer/profile.js");
const VIEWER_CODE: &str = include_str!("viewer/viewer.js");
const MAPLIBRE_JS: &str = include_str!("viewer/vendor/maplibre-5.24.0/maplibre-gl.js");
const MAPLIBRE_CSS: &str = include_str!("viewer/vendor/maplibre-5.24.0/maplibre-gl.css");
const MAPLIBRE_LICENSE: &str = include_str!("viewer/vendor/maplibre-5.24.0/LICENSE.txt");

const BASEMAP_HEAD: &[&str] = &[HEAD, MAPLIBRE_CSS];
const BEFORE_DATA: &[&str] = &[
    "\n",
    CSS,
    "</style>\n</head>\n<body>\n",
    BODY,
    "\n<script id=\"export-data\" type=\"application/json\">{",
];
const BEGIN_MODEL: &str = "\"model\":";
const BEGIN_IMAGES: &str = ",\"images\":[";
const BEGIN_PROFILES: &str = "],\"profiles\":";
const BEGIN_GOOGLE: &str = ",\"google_preview\":";
const END_DATA: &str = "}</script>\n";
const AFTER_RUNTIME: &[&str] = &[
    "\n</script>\n<script>\n(() => {\n'use strict';\n",
    MAP_CODE,
    "\n",
    GOOGLE_CODE,
    "\n",
    PROFILE_CODE,
    "\n",
    VIEWER_CODE,
    "\n})();\n</script>\n</body>\n</html>\n",
];
const BEGIN_LICENSE: &str = "<!--\nMapLibre GL JS 5.24.0\n";
const END_LICENSE: &str = "\n-->\n<script>\n";

fn maplibre_runtime() -> &'static str {
    // The sourcemap isn't part of the export. Keep the checked-in vendor bytes intact.
    MAPLIBRE_JS
        .strip_suffix("//# sourceMappingURL=maplibre-gl.js.map\n")
        .unwrap_or(MAPLIBRE_JS)
}

/// Embedded bytes other than variable serialized model, profile and image data.
pub(super) fn fixed_html_bytes() -> u64 {
    BASEMAP_HEAD
        .iter()
        .chain(BEFORE_DATA)
        .chain(AFTER_RUNTIME)
        .map(|part| part.len() as u64)
        .sum::<u64>()
        + (BEGIN_MODEL.len()
            + BEGIN_IMAGES.len()
            + BEGIN_PROFILES.len()
            + BEGIN_GOOGLE.len()
            + END_DATA.len()
            + BEGIN_LICENSE.len()
            + END_LICENSE.len()
            + MAPLIBRE_LICENSE.len()
            + maplibre_runtime().len()) as u64
}

/// Escape the HTML parser's script delimiters without building another copy of the payload.
struct ScriptJson<'a, W>(&'a mut W);

impl<W: Write> Write for ScriptJson<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut start = 0;
        for (index, byte) in bytes.iter().enumerate() {
            let escaped: &[u8] = match byte {
                b'<' => br"\u003c",
                b'>' => br"\u003e",
                b'&' => br"\u0026",
                _ => continue,
            };
            self.0.write_all(&bytes[start..index])?;
            self.0.write_all(escaped)?;
            start = index + 1;
        }
        self.0.write_all(&bytes[start..])?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

pub(super) fn write_json<W: Write>(writer: &mut W, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(ScriptJson(writer), value).map_err(io::Error::from)
}

fn write_images<W: Write>(writer: &mut W, images: &[CoverageImage]) -> io::Result<()> {
    for (index, image) in images.iter().enumerate() {
        if index > 0 {
            writer.write_all(b",")?;
        }
        writer.write_all(b"{")?;
        if let Some(site_id) = image.site_id {
            write!(writer, "\"site_id\":{site_id},")?;
        }
        write!(
            writer,
            "\"width\":{},\"height\":{},\"corners\":",
            image.width, image.height
        )?;
        write_json(writer, &image.corners)?;
        writer.write_all(b",\"png\":\"")?;
        {
            let mut encoder = EncoderWriter::new(&mut *writer, &STANDARD);
            encoder.write_all(&image.png)?;
            encoder.finish()?;
        }
        writer.write_all(b"\"}")?;
    }
    Ok(())
}

fn write_document<W: Write>(
    mut writer: W,
    model: &WebMapModel,
    images: &[CoverageImage],
    profiles: &[(PairKey, WebProfileStatus)],
    google_preview: Option<&GoogleStaticPreview>,
) -> io::Result<()> {
    for part in BASEMAP_HEAD.iter().chain(BEFORE_DATA) {
        writer.write_all(part.as_bytes())?;
    }
    writer.write_all(BEGIN_MODEL.as_bytes())?;
    write_json(&mut writer, model)?;
    writer.write_all(BEGIN_IMAGES.as_bytes())?;
    write_images(&mut writer, images)?;
    writer.write_all(BEGIN_PROFILES.as_bytes())?;
    write_json(&mut writer, &profiles)?;
    writer.write_all(BEGIN_GOOGLE.as_bytes())?;
    write_json(&mut writer, &google_preview)?;
    finish_document(writer, true)
}

pub(super) fn write_aggregate<W: Write>(
    writer: W,
    aggregate: &AggregateMapV1,
    control: &ExportControl,
) -> Result<(), String> {
    let mut writer = control.writer(writer);
    let write = || -> io::Result<()> {
        let head = if aggregate.remote_background {
            BASEMAP_HEAD
        } else {
            // Enforce the author's offline choice even if viewer code changes.
            &[OFFLINE_HEAD]
        };
        for part in head.iter().chain(BEFORE_DATA) {
            writer.write_all(part.as_bytes())?;
        }
        writer.write_all(br#""aggregate":"#)?;
        write_json(&mut writer, aggregate)?;
        finish_document(writer, aggregate.remote_background)
    };
    write().map_err(|error| error.to_string())
}

const OFFLINE_HEAD: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<link rel="icon" href="data:,">
<meta name="referrer" content="no-referrer">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'">
<title>RidgeCast coverage</title>
<style>"#;

fn finish_document<W: Write>(mut writer: W, with_basemap: bool) -> io::Result<()> {
    writer.write_all(END_DATA.as_bytes())?;
    if with_basemap {
        for part in [
            BEGIN_LICENSE,
            MAPLIBRE_LICENSE,
            END_LICENSE,
            maplibre_runtime(),
        ] {
            writer.write_all(part.as_bytes())?;
        }
    } else {
        writer.write_all(b"<script>")?;
    }
    for part in AFTER_RUNTIME {
        writer.write_all(part.as_bytes())?;
    }
    writer.flush()
}

pub(super) fn write_html<W: Write>(
    writer: W,
    model: &WebMapModel,
    images: &[CoverageImage],
    profiles: &[(PairKey, WebProfileStatus)],
    google_preview: Option<&GoogleStaticPreview>,
    control: &ExportControl,
) -> Result<(), String> {
    write_document(
        control.writer(writer),
        model,
        images,
        profiles,
        google_preview,
    )
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests;
