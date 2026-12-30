//! Provider-declared paired raw/edited XYZ CSV archives, with independent horizontal/Z units.
use super::*;
use std::io::{BufRead, BufReader};

const MAX_LINE_BYTES: usize = 256;
const MAX_ROWS: u64 = 8_000_000;
const CSV_WORK_BYTES: u64 = 8 * 1024 * 1024;

pub(super) fn validate(asset: &RemoteAsset) -> SurfaceResult<()> {
    let ground = asset.ground.as_ref().ok_or_else(|| {
        malformed("XYZ CSV surface requires its matching edited bare-earth archive")
    })?;
    if asset.surface.url == ground.url {
        return Err(malformed(
            "raw and edited XYZ products must identify distinct archives",
        ));
    }
    for spec in [&asset.surface, ground] {
        let code = spec
            .epsg
            .ok_or_else(|| malformed("XYZ CSV requires an explicit horizontal EPSG declaration"))?;
        crs::Transform::new(code)?;
        let scale = spec
            .vertical_scale_m
            .ok_or_else(|| malformed("XYZ CSV requires explicitly declared vertical units"))?;
        if !scale.is_finite() || scale <= 0.0 {
            return Err(malformed("invalid XYZ CSV vertical scale"));
        }
    }
    Ok(())
}
pub(super) fn prepare(pairs: &mut [SurfacePair], ctx: &ReadContext) -> SurfaceResult<()> {
    for pair in pairs {
        pair.density_applicable = false;
        // A missing edited product must stay missing; raw minima are not a ground model.
        if !pair.has_classified_ground {
            for (index, (value, support)) in pair
                .dtm
                .data
                .iter_mut()
                .zip(&mut pair.support.cells)
                .enumerate()
            {
                if index.is_multiple_of(1024) {
                    ctx.check()?;
                }
                *value = NODATA;
                support.clear_ground();
            }
        }
        pair.has_classified_ground = true;
    }
    ctx.check()
}
pub(super) fn build_object(
    bytes: Vec<u8>,
    spec: &AssetSpec,
    ground: bool,
    area: &geometry::RequestGeometry,
    ctx: &ReadContext,
    pairs: &mut [SurfacePair],
    report: &mut SurfaceBuildReport,
) -> SurfaceResult<()> {
    ctx.check()?;
    validate_archive(&bytes)?;
    memory::admit_bytes(CSV_WORK_BYTES)?;
    let transform = crs::Transform::new(
        spec.epsg
            .ok_or_else(|| malformed("XYZ CSV has no horizontal EPSG"))?,
    )?;
    let scale = spec
        .vertical_scale_m
        .ok_or_else(|| malformed("XYZ CSV has no declared Z units"))?;
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(malformed)?;
    let mut selected = Vec::new();
    let mut total = 0u64;
    for index in 0..archive.len() {
        ctx.check()?;
        let name = archive
            .name_for_index(index)
            .ok_or_else(|| malformed("missing XYZ ZIP directory member"))?;
        if name.len() > 1024 {
            return Err(malformed("XYZ ZIP member name exceeds allowance"));
        }
        if !name.to_ascii_lowercase().ends_with(".csv") {
            continue;
        }
        let member = archive.by_index(index).map_err(malformed)?;
        if member.is_dir() {
            continue;
        }
        if member.encrypted() {
            return Err(malformed("encrypted XYZ archives are unsupported"));
        }
        total = memory::add(total, member.size())?;
        if total > MAX_ARCHIVE_INFLATED {
            return Err(memory::too_large("XYZ ZIP exceeds inflated-byte allowance"));
        }
        selected.push(index);
    }
    if selected.is_empty() {
        return Err(malformed("XYZ ZIP contains no CSV point member"));
    }
    let cells = pairs.iter().try_fold(0usize, |total, pair| {
        total
            .checked_add(pair.dsm.data.len())
            .ok_or_else(|| memory::too_large("XYZ aggregate cell count overflow"))
    })?;
    let mut aggregate = compiler::cpu::NodeAggregate::new(
        cells as u64,
        1,
        memory::available().saturating_sub(CSV_WORK_BYTES),
    )?;
    let mut chunk = Vec::new();
    chunk
        .try_reserve_exact(memory::CHUNK_POINTS)
        .map_err(|error| memory::too_large(error.to_string()))?;
    let mut rows = 0u64;
    let mut inflated = 0u64;
    for index in selected {
        let member = archive.by_index(index).map_err(malformed)?;
        let mut reader = BufReader::with_capacity(memory::ENCODED_IO_BYTES as usize, member);
        let mut line = Vec::with_capacity(MAX_LINE_BYTES + 1);
        let mut first = true;
        loop {
            if rows.is_multiple_of(1024) {
                ctx.check()?;
            }
            line.clear();
            let count = reader
                .by_ref()
                .take((MAX_LINE_BYTES + 1) as u64)
                .read_until(b'\n', &mut line)
                .map_err(io_error)?;
            if count == 0 {
                break;
            }
            inflated = memory::add(inflated, count as u64)?;
            if inflated > MAX_ARCHIVE_INFLATED || count > MAX_LINE_BYTES {
                return Err(memory::too_large(
                    "XYZ CSV exceeds line or inflated-byte allowance",
                ));
            }
            let text = std::str::from_utf8(&line)
                .map_err(malformed)?
                .trim()
                .trim_start_matches('\u{feff}');
            if text.is_empty() {
                continue;
            }
            let mut columns = text.split(',');
            let mut fields = [""; 3];
            for field in &mut fields {
                let raw = columns
                    .next()
                    .ok_or_else(|| malformed("XYZ CSV requires exactly three x,y,z columns"))?
                    .trim();
                *field = if raw.starts_with('"') || raw.ends_with('"') {
                    if raw.len() < 2
                        || !raw.starts_with('"')
                        || !raw.ends_with('"')
                        || raw[1..raw.len() - 1].contains('"')
                    {
                        return Err(malformed("XYZ CSV has unsupported quoting"));
                    }
                    &raw[1..raw.len() - 1]
                } else {
                    raw
                };
            }
            if columns.next().is_some() {
                return Err(malformed("XYZ CSV has unsupported extra columns"));
            }
            if first
                && fields
                    .iter()
                    .zip(["x", "y", "z"])
                    .all(|(value, name)| value.eq_ignore_ascii_case(name))
            {
                first = false;
                continue;
            }
            first = false;
            let mut xyz = [0.0; 3];
            for (value, field) in xyz.iter_mut().zip(fields) {
                *value = field
                    .parse::<f64>()
                    .map_err(|_| malformed("XYZ CSV contains a nonnumeric coordinate"))?;
                if !value.is_finite() {
                    return Err(malformed("XYZ CSV contains a non-finite coordinate"));
                }
            }
            rows += 1;
            if rows > MAX_ROWS {
                return Err(memory::too_large("XYZ CSV exceeds point-row allowance"));
            }
            let point = las::Point {
                x: xyz[0],
                y: xyz[1],
                z: xyz[2],
                classification: las::point::Classification::new(if ground { 2 } else { 1 })
                    .map_err(malformed)?,
                ..Default::default()
            };
            if let Some(point) = project(point, &transform, scale, area) {
                chunk.push(point);
            }
            if chunk.len() == memory::CHUNK_POINTS {
                aggregate.ingest(pairs, &chunk, &ctx.cancel)?;
                chunk.clear();
            }
        }
    }
    aggregate.ingest(pairs, &chunk, &ctx.cancel)?;
    ctx.check()?;
    let accepted = aggregate.accepted;
    if ground {
        aggregate.commit_ground_only(pairs, &ctx.cancel)?;
    } else {
        aggregate.commit_cancellable(pairs, &ctx.cancel)?;
    }
    report.selected_nodes += 1;
    report.decoded_nodes += 1;
    report.empty_nodes += u64::from(accepted == 0);
    report.accepted_points = report.accepted_points.saturating_add(accepted);
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    pub(in crate::engine::lidar::surface::remote_points) fn archive(text: &str) -> Vec<u8> {
        use std::io::Write;
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file("points.csv", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(text.as_bytes()).unwrap();
        writer.finish().unwrap().into_inner()
    }
    fn fixtures() -> (
        ReadContext,
        geometry::RequestGeometry,
        AssetSpec,
        Vec<SurfacePair>,
    ) {
        let ctx = ReadContext {
            resolution_m: None,
            cancel: std::sync::Arc::new(AtomicBool::new(false)),
            generation: crate::engine::download_tracker::current_download_generation(),
            bounds: crate::engine::lidar::net::world_bounds(),
        };
        let area = geometry::RequestGeometry {
            frame: LocalFrame::centered(0.0, 0.0),
            rings: vec![vec![(0.0, 0.0), (4.0, 0.0), (4.0, 4.0), (0.0, 4.0)]],
            crops: vec![(0.0, 4.0, 0.0, 4.0)],
        };
        let mut spec = AssetSpec::new("https://fixture.invalid/points.zip");
        spec.epsg = Some(3857);
        spec.vertical_scale_m = Some(0.3048);
        let pairs = surface_pairs_for_crops(&area.crops, 1.0).unwrap();
        (ctx, area, spec, pairs)
    }
    #[test]
    fn raw_and_edited_csv_supply_distinct_surfaces_without_invented_density() {
        let (ctx, area, spec, mut pairs) = fixtures();
        let mut report = SurfaceBuildReport::default();
        prepare(&mut pairs, &ctx).unwrap();
        build_object(
            archive("x,y,z\n0.5,1.5,10\n0.5,1.5,20\n"),
            &spec,
            false,
            &area,
            &ctx,
            &mut pairs,
            &mut report,
        )
        .unwrap();
        assert!(
            pairs[0].dtm.data.iter().all(|value| *value == NODATA),
            "raw minima cannot stand in for the required edited ground"
        );
        build_object(
            archive("0.5,1.5,3\n"),
            &spec,
            true,
            &area,
            &ctx,
            &mut pairs,
            &mut report,
        )
        .unwrap();
        assert_eq!(
            (
                report.selected_nodes,
                report.decoded_nodes,
                report.accepted_points
            ),
            (2, 2, 3)
        );
        assert_eq!(
            pairs[0]
                .support
                .cells
                .iter()
                .map(|cell| u64::from(cell.surface_returns))
                .sum::<u64>(),
            2
        );
        assert_eq!(
            pairs[0]
                .support
                .cells
                .iter()
                .map(|cell| u64::from(cell.ground_returns))
                .sum::<u64>(),
            1
        );
        assert_eq!(
            pairs[0]
                .occupancy
                .total
                .iter()
                .map(|value| u64::from(*value))
                .sum::<u64>(),
            2
        );
        assert!(
            pairs[0]
                .dsm
                .data
                .iter()
                .any(|value| (*value - 6.096).abs() < 1e-5)
        );
        assert!(
            pairs[0]
                .dtm
                .data
                .iter()
                .any(|value| (*value - 0.9144).abs() < 1e-5)
        );
        assert!(
            pairs[0]
                .try_density()
                .unwrap()
                .percent
                .iter()
                .all(|value| *value == geometry::DENSITY_NODATA)
        );
    }
    #[test]
    fn malformed_edited_csv_rolls_back_and_long_rows_and_cancel_are_bounded() {
        let (ctx, area, spec, mut pairs) = fixtures();
        let mut report = SurfaceBuildReport::default();
        prepare(&mut pairs, &ctx).unwrap();
        assert!(
            build_object(
                archive("0.5,1.5,3\nnot-a-point\n"),
                &spec,
                true,
                &area,
                &ctx,
                &mut pairs,
                &mut report
            )
            .is_err()
        );
        assert!(pairs[0].dtm.data.iter().all(|value| *value == NODATA));
        assert_eq!(report.decoded_nodes, 0);
        let error = build_object(
            archive(&"0".repeat(MAX_LINE_BYTES + 1)),
            &spec,
            false,
            &area,
            &ctx,
            &mut pairs,
            &mut report,
        )
        .unwrap_err();
        assert_eq!(error.code, SurfaceErrorCode::SurfaceTooLarge);
        ctx.cancel.store(true, Ordering::Release);
        assert_eq!(
            build_object(
                archive("0,0,0\n"),
                &spec,
                false,
                &area,
                &ctx,
                &mut pairs,
                &mut report
            )
            .unwrap_err()
            .code,
            SurfaceErrorCode::Canceled
        );
    }
}
