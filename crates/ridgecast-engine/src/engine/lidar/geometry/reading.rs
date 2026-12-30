//! Bounded readers for our prepared-raster cache, including the blob envelope.
use super::super::surface::{memory, try_filled_vec};
use super::*;
use std::io::{BufRead, Read};
use tiff::decoder::{Decoder, DecodingResult};
type RasterDecoder = Decoder<std::io::Cursor<Vec<u8>>>;
/// Memory reserved for zstd/TIFF decoder state and tag parsing; subtracted from available
/// memory before sizing any file, shuffle or pixel buffer.
const CODEC_AND_TAGS: u64 = 136 * 1024 * 1024;
fn bad(error: impl std::fmt::Display) -> SurfaceError {
    SurfaceError::new(SurfaceErrorCode::SurfaceIncomplete, error.to_string())
}
fn large(detail: impl AsRef<str>) -> SurfaceError {
    SurfaceError::new(SurfaceErrorCode::SurfaceTooLarge, detail)
}

/// Reads `input` to the end, failing with `SurfaceTooLarge` rather than growing past `limit`
/// bytes or aborting on allocation failure.
fn read_bounded(mut input: impl Read, limit: usize) -> SurfaceResult<Vec<u8>> {
    let mut result = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = input.read(&mut chunk).map_err(bad)?;
        if n == 0 {
            return Ok(result);
        }
        let needed = result
            .len()
            .checked_add(n)
            .filter(|&n| n <= limit)
            .ok_or_else(|| large("surface envelope exceeds available decoding capacity"))?;
        if needed > result.capacity() {
            let target = needed.max(result.capacity().saturating_mul(2)).min(limit);
            result
                .try_reserve_exact(target - result.len())
                .map_err(|e| large(e.to_string()))?;
        }
        result.extend_from_slice(&chunk[..n]);
    }
}

/// Opens a prepared raster (plain or zstd blob) as a TIFF decoder, returning it with the byte
/// budget left for pixel data. Sizes every buffer from currently available memory and refuses
/// with `SurfaceTooLarge` instead of allocating past it. Blocking file I/O.
pub(super) fn decoder(path: &Path) -> SurfaceResult<(RasterDecoder, usize)> {
    let available = memory::available();
    let limit = available.saturating_sub(CODEC_AND_TAGS) / 4;
    let file = crate::offline_verification::open_source(path).map_err(bad)?;
    if file.metadata().map_err(bad)?.len() > limit {
        return Err(large("surface file exceeds available decoding capacity"));
    }
    let mut input = std::io::BufReader::new(file);
    let compressed = crate::engine::terrain::blob::is_compressed(input.fill_buf().map_err(bad)?);
    let bytes = if compressed {
        let mut stream = zstd::stream::read::Decoder::new(input).map_err(bad)?;
        stream.window_log_max(27).map_err(bad)?;
        // The writer byte-shuffles in 4-byte lanes (all byte 0s, then all byte 1s, ...) to help
        // zstd; this undoes it, leaving any trailing partial group untouched.
        let shuffled = read_bounded(stream, limit as usize)?;
        let mut bytes = try_filled_vec(shuffled.len(), 0u8)?;
        let groups = bytes.len() / 4;
        for lane in 0..4 {
            for group in 0..groups {
                bytes[group * 4 + lane] = shuffled[lane * groups + group];
            }
        }
        bytes[groups * 4..].copy_from_slice(&shuffled[groups * 4..]);
        bytes
    } else {
        read_bounded(input, limit as usize)?
    };
    validate_tags(&bytes)?;
    let payload_limit =
        (available.saturating_sub(CODEC_AND_TAGS + bytes.capacity() as u64) / 2) as usize;
    let mut limits = tiff::decoder::Limits::default();
    limits.decoding_buffer_size = payload_limit;
    limits.intermediate_buffer_size = 128 * 1024 * 1024;
    limits.ifd_value_size = 1024 * 1024;
    Ok((
        Decoder::new(std::io::Cursor::new(bytes))
            .map_err(bad)?
            .with_limits(limits),
        payload_limit,
    ))
}

/// The current producer emits classic single-band TIFFs with one IFD. Bound
/// directory and tag payload claims before Decoder::new reads its first IFD.
fn validate_tags(bytes: &[u8]) -> SurfaceResult<()> {
    let little = bytes.starts_with(b"II");
    if !little && !bytes.starts_with(b"MM") {
        return Err(bad("invalid surface TIFF byte order"));
    }
    let u16_at = |n: usize| -> SurfaceResult<u16> {
        let word: [u8; 2] = bytes
            .get(n..n + 2)
            .ok_or_else(|| bad("truncated TIFF metadata"))?
            .try_into()
            .map_err(bad)?;
        Ok(if little {
            u16::from_le_bytes(word)
        } else {
            u16::from_be_bytes(word)
        })
    };
    let u32_at = |n: usize| -> SurfaceResult<u32> {
        let word: [u8; 4] = bytes
            .get(n..n + 4)
            .ok_or_else(|| bad("truncated TIFF metadata"))?
            .try_into()
            .map_err(bad)?;
        Ok(if little {
            u32::from_le_bytes(word)
        } else {
            u32::from_be_bytes(word)
        })
    };
    if u16_at(2)? != 42 {
        return Err(bad("unsupported prepared TIFF layout"));
    }
    let offset = u32_at(4)? as usize;
    let count = u16_at(offset)? as usize;
    if count > 4096 {
        return Err(large("surface TIFF contains too many tags"));
    }
    let mut metadata = 0u64;
    for index in 0..count {
        let entry = offset + 2 + index * 12;
        let unit = match u16_at(entry + 2)? {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 | 11 | 13 => 4,
            5 | 10 | 12 => 8,
            _ => return Err(bad("invalid TIFF tag type")),
        };
        let size = u64::from(u32_at(entry + 4)?) * unit;
        metadata = metadata.saturating_add(size);
        if size > 1024 * 1024 || metadata > 4 * 1024 * 1024 {
            return Err(large("surface TIFF metadata exceeds its allowance"));
        }
        if size > 4 && u64::from(u32_at(entry + 8)?).saturating_add(size) > bytes.len() as u64 {
            return Err(bad("TIFF tag payload extends past its file"));
        }
    }
    Ok(())
}

/// Where a decoded GeoTIFF sits in its local frame.
pub(super) struct Georeference {
    pub origin_x: f64,
    pub origin_y: f64,
    pub resolution_m: f64,
}

/// Reads the tiepoint and pixel scale shared by every surface raster.
///
/// GDAL tiepoints address the *upper-left corner* of the upper-left pixel; the
/// rasters here address cell centers, so the origin is shifted by half a cell.
/// A missing or zero scale falls back to `resolution_m`.
pub(super) fn georeference(decoder: &mut RasterDecoder, resolution_m: f64) -> Georeference {
    let tiepoint = decoder
        .get_tag_f64_vec(tiff::tags::Tag::ModelTiepointTag)
        .unwrap_or_default();
    let scale = decoder
        .get_tag_f64_vec(tiff::tags::Tag::ModelPixelScaleTag)
        .unwrap_or_default();
    let pixel_size = scale.first().copied().unwrap_or(resolution_m).abs();
    Georeference {
        origin_x: tiepoint.get(3).copied().unwrap_or(0.0) + pixel_size / 2.0,
        origin_y: tiepoint.get(4).copied().unwrap_or(0.0) - pixel_size / 2.0,
        resolution_m: if pixel_size > 0.0 {
            pixel_size
        } else {
            resolution_m
        },
    }
}

/// Decodes the single-band raster into a typed buffer, refusing when the (at least 4 bytes per
/// sample) decoded size would exceed `limit`.
pub(super) fn image(decoder: &mut RasterDecoder, limit: usize) -> SurfaceResult<DecodingResult> {
    let (width, height) = decoder.dimensions().map_err(bad)?;
    let tiff::ColorType::Gray(bits) = decoder.colortype().map_err(bad)? else {
        return Err(bad("surface raster is not single-band grayscale"));
    };
    let count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| large("surface dimension overflow"))?;
    let bytes = count
        .checked_mul(usize::from(bits).div_ceil(8).max(4))
        .ok_or_else(|| large("surface sample size overflow"))?;
    if bytes > limit {
        return Err(large("decoded surface exceeds available memory"));
    }
    let format = decoder
        .get_tag_u16_vec(tiff::tags::Tag::SampleFormat)
        .map_or(1, |v| v.first().copied().unwrap_or(1));
    let mut image = match (format, bits) {
        (1, 8) => DecodingResult::U8(try_filled_vec(count, 0)?),
        (1, 16) => DecodingResult::U16(try_filled_vec(count, 0)?),
        (2, 16) => DecodingResult::I16(try_filled_vec(count, 0)?),
        (2, 32) => DecodingResult::I32(try_filled_vec(count, 0)?),
        (3, 32) => DecodingResult::F32(try_filled_vec(count, 0.0)?),
        (3, 64) => DecodingResult::F64(try_filled_vec(count, 0.0)?),
        _ => return Err(bad("unsupported surface sample format")),
    };
    decoder.read_image_to_buffer(&mut image).map_err(bad)?;
    Ok(image)
}

/// Widens decoded samples to `f32` with a fallible allocation.
pub(super) fn floats<T: Into<f64>>(values: Vec<T>) -> SurfaceResult<Vec<f32>> {
    let mut output = Vec::new();
    output
        .try_reserve_exact(values.len())
        .map_err(|e| large(e.to_string()))?;
    output.extend(values.into_iter().map(|v| v.into() as f32));
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raster_memory_cached_payload_and_forged_tiff_claims_refuse_before_decode() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bounded.tif");
        let limit = CODEC_AND_TAGS + 4 * 1024;
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(1025).unwrap();
        drop(file);
        assert_eq!(
            memory::with_available(limit, || decoder(&path))
                .err()
                .unwrap()
                .code,
            SurfaceErrorCode::SurfaceTooLarge
        );
        let compressed = zstd::stream::encode_all(&[0u8; 8192][..], 1).unwrap();
        std::fs::write(&path, compressed).unwrap();
        assert_eq!(
            memory::with_available(limit, || decoder(&path))
                .err()
                .unwrap()
                .code,
            SurfaceErrorCode::SurfaceTooLarge
        );
        // Independent classic TIFF: one double-valued tag advertises an
        // enormous payload in a file only 26 bytes long.
        let mut forged = b"II\x2a\x00\x08\x00\x00\x00\x01\x00".to_vec();
        forged.extend_from_slice(&33550u16.to_le_bytes());
        forged.extend_from_slice(&12u16.to_le_bytes());
        forged.extend_from_slice(&u32::MAX.to_le_bytes());
        forged.extend_from_slice(&26u32.to_le_bytes());
        forged.extend_from_slice(&0u32.to_le_bytes());
        std::fs::write(&path, forged).unwrap();
        assert_eq!(
            decoder(&path).err().unwrap().code,
            SurfaceErrorCode::SurfaceTooLarge
        );
    }
}
