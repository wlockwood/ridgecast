//! Bounded selected-tile LERC decoding. TIFF still supplies layout and georeferencing.
use super::*;
use tiff::decoder::ChunkType;

pub(super) struct LercChunks {
    offsets: Vec<u64>,
    sizes: Vec<u64>,
    dimensions: (u32, u32),
    data_type: u32,
    compression: u32,
}

impl LercChunks {
    pub(super) fn inspect<R: Read + Seek>(decoder: &mut Decoder<R>) -> SurfaceResult<Option<Self>> {
        if decoder
            .find_tag(Tag::Compression)
            .map_err(tiff_error)?
            .is_none()
            || decoder
                .get_tag_unsigned::<u16>(Tag::Compression)
                .map_err(tiff_error)?
                != 34887
        {
            return Ok(None);
        }
        let bits = decoder
            .get_tag_unsigned::<u16>(Tag::BitsPerSample)
            .map_err(tiff_error)?;
        let format = decoder
            .find_tag(Tag::SampleFormat)
            .map_err(tiff_error)?
            .map(|_| {
                decoder
                    .get_tag_unsigned::<u16>(Tag::SampleFormat)
                    .map_err(tiff_error)
            })
            .transpose()?
            .unwrap_or(1);
        let data_type = match (format, bits) {
            (2, 8) => 0,
            (1, 8) => 1,
            (2, 16) => 2,
            (1, 16) => 3,
            (2, 32) => 4,
            (1, 32) => 5,
            (3, 32) => 6,
            (3, 64) => 7,
            _ => return Err(invalid("unsupported LERC TIFF numeric sample type")),
        };
        if decoder
            .find_tag(Tag::Predictor)
            .map_err(tiff_error)?
            .is_some()
            && decoder
                .get_tag_unsigned::<u16>(Tag::Predictor)
                .map_err(tiff_error)?
                != 1
        {
            return Err(invalid("LERC TIFF cannot combine a TIFF sample predictor"));
        }
        let parameters = decoder
            .find_tag(Tag::Unknown(50674))
            .map_err(tiff_error)?
            .map(|_| {
                decoder
                    .get_tag_u32_vec(Tag::Unknown(50674))
                    .map_err(tiff_error)
            })
            .transpose()?;
        let compression = match parameters.as_deref() {
            None => 0,
            Some([_, compression @ 0..=2]) => *compression,
            _ => return Err(invalid("unsupported TIFF LERC parameters")),
        };
        let (offset_tag, size_tag) = match decoder.get_chunk_type() {
            ChunkType::Tile => (Tag::TileOffsets, Tag::TileByteCounts),
            ChunkType::Strip => (Tag::StripOffsets, Tag::StripByteCounts),
        };
        let offsets = decoder.get_tag_u64_vec(offset_tag).map_err(tiff_error)?;
        let sizes = decoder.get_tag_u64_vec(size_tag).map_err(tiff_error)?;
        let dimensions = decoder.chunk_dimensions();
        let (width, height) = decoder.dimensions().map_err(tiff_error)?;
        if dimensions.0 == 0 || dimensions.1 == 0 || width == 0 || height == 0 {
            return Err(invalid("empty LERC grid"));
        }
        let expected =
            u64::from(width.div_ceil(dimensions.0)) * u64::from(height.div_ceil(dimensions.1));
        if expected != offsets.len() as u64 || offsets.len() != sizes.len() {
            return Err(invalid("LERC TIFF chunk directory does not match its grid"));
        }
        Ok(Some(Self {
            offsets,
            sizes,
            dimensions,
            data_type,
            compression,
        }))
    }

    pub(super) fn read_chunk<R: Read + Seek>(
        &self,
        decoder: &mut Decoder<R>,
        id: u32,
        valid: (u32, u32),
        nodata: Option<f64>,
        scale: f64,
        ctx: &ReadContext,
    ) -> SurfaceResult<Vec<f32>> {
        ctx.check()?;
        let index = id as usize;
        let offset = *self
            .offsets
            .get(index)
            .ok_or_else(|| invalid("invalid LERC TIFF tile index"))?;
        let size = *self
            .sizes
            .get(index)
            .ok_or_else(|| invalid("invalid LERC TIFF tile size"))?;
        if size == 0 || size > CHUNK_BYTES as u64 || offset.checked_add(size).is_none() {
            return Err(oversized(
                "LERC compressed TIFF tile exceeds its byte limit",
            ));
        }
        let reader = decoder.inner();
        reader
            .seek(SeekFrom::Start(offset))
            .map_err(|e| stream_error(e, "LERC tile seek failed"))?;
        let mut encoded = vec![0; size as usize];
        for bytes in encoded.chunks_mut(64 * 1024) {
            ctx.check()?;
            reader
                .read_exact(bytes)
                .map_err(|e| stream_error(e, "LERC tile read failed"))?;
        }
        let blob = match self.compression {
            0 => encoded,
            1 => expand(flate2::read::ZlibDecoder::new(Cursor::new(encoded)), ctx)?,
            2 => {
                let mut decoder = zstd::stream::read::Decoder::new(Cursor::new(encoded))
                    .map_err(|_| invalid("invalid Zstandard LERC tile"))?;
                decoder
                    .window_log_max(25)
                    .map_err(|_| invalid("invalid LERC compression window"))?;
                expand(decoder, ctx)?
            }
            _ => return Err(invalid("unsupported LERC tile compression")),
        };
        decode_blob(
            &blob,
            self.dimensions,
            valid,
            self.data_type,
            nodata,
            scale,
            ctx,
        )
    }
}

fn expand(mut reader: impl Read, ctx: &ReadContext) -> SurfaceResult<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        ctx.check()?;
        let size = reader
            .read(&mut buffer)
            .map_err(|_| invalid("invalid compressed LERC tile"))?;
        if size == 0 {
            return Ok(output);
        }
        if output.len() + size > CHUNK_BYTES {
            return Err(oversized("expanded LERC tile exceeds its byte limit"));
        }
        output.extend_from_slice(&buffer[..size]);
    }
}

/// Validate the fixed Lerc2 header before calling native code. In particular,
/// native header arithmetic must never receive overflowing raster dimensions.
fn header(
    blob: &[u8],
    storage: (u32, u32),
    valid: (u32, u32),
    expected_type: u32,
) -> SurfaceResult<(usize, usize)> {
    let int = |offset: usize| -> SurfaceResult<i32> {
        let bytes = blob
            .get(offset..offset + 4)
            .ok_or_else(|| invalid("truncated LERC tile header"))?;
        Ok(i32::from_le_bytes(
            bytes
                .try_into()
                .map_err(|_| invalid("invalid LERC header"))?,
        ))
    };
    if !blob.starts_with(b"Lerc2 ") {
        return Err(invalid("numeric TIFF requires a Lerc2 tile"));
    }
    let version = int(6)?;
    if !(2..=6).contains(&version) {
        return Err(invalid("unsupported LERC tile version"));
    }
    let start = if version >= 3 { 14 } else { 10 };
    let height = int(start)?;
    let width = int(start + 4)?;
    let depth = if version >= 4 { int(start + 8)? } else { 1 };
    let next = start + if version >= 4 { 12 } else { 8 };
    let valid_count = int(next)?;
    let microblock = int(next + 4)?;
    let size = int(next + 8)?;
    let data_type = int(next + 12)?;
    let cells = i64::from(width) * i64::from(height);
    if width <= 0
        || height <= 0
        || valid.0 == 0
        || valid.1 == 0
        || valid.0 > width as u32
        || valid.1 > height as u32
        || depth != 1
        || cells > (CHUNK_BYTES / 8) as i64
        || width as u32 > storage.0
        || height as u32 > storage.1
        || (width as u32 != storage.0 && width as u32 != valid.0)
        || (height as u32 != storage.1 && height as u32 != valid.1)
        || valid_count < 0
        || i64::from(valid_count) > cells
        || microblock <= 0
        || microblock > 32
        || size <= 0
        || size as usize != blob.len()
        || data_type != expected_type as i32
        || (version >= 6 && int(next + 16)? != 0)
    {
        return Err(invalid(
            "LERC tile layout conflicts with its bounded single-band TIFF grid",
        ));
    }
    Ok((width as usize, height as usize))
}

fn decode_blob(
    blob: &[u8],
    storage: (u32, u32),
    valid: (u32, u32),
    data_type: u32,
    nodata: Option<f64>,
    scale: f64,
    ctx: &ReadContext,
) -> SurfaceResult<Vec<f32>> {
    let (width, height) = header(blob, storage, valid, data_type)?;
    let info = ::lerc::get_blob_info(blob).map_err(|_| invalid("invalid LERC tile metadata"))?;
    if info.width as usize != width
        || info.height as usize != height
        || info.depth != 1
        || info.bands != 1
        || info.masks > 1
        || info.uses_nodata != 0
        || info.data_type != data_type
        || info.blob_size as usize != blob.len()
    {
        return Err(invalid(
            "LERC tile metadata conflicts with TIFF sample layout",
        ));
    }
    ctx.check()?;
    macro_rules! decode {
        ($type:ty, $variant:ident) => {{
            let (values, mask) =
                ::lerc::decode::<$type>(blob, width, height, 1, 1, info.masks as usize)
                    .map_err(|_| invalid("LERC numeric tile could not be decoded"))?;
            (DecodingResult::$variant(values), mask)
        }};
    }
    let (decoded, mask) = match data_type {
        0 => decode!(i8, I8),
        1 => decode!(u8, U8),
        2 => decode!(i16, I16),
        3 => decode!(u16, U16),
        4 => decode!(i32, I32),
        5 => decode!(u32, U32),
        6 => decode!(f32, F32),
        7 => decode!(f64, F64),
        _ => return Err(invalid("unsupported LERC numeric type")),
    };
    let mut pixels = numeric_pixels(decoded, nodata, scale, Some(ctx))?;
    if let Some(mask) = mask {
        if mask.len() != pixels.len() || mask.iter().any(|value| *value > 1) {
            return Err(invalid("invalid LERC validity mask"));
        }
        for (pixel, valid) in pixels.iter_mut().zip(mask) {
            if valid == 0 {
                *pixel = f32::NAN;
            }
        }
    }
    if width == valid.0 as usize && height == valid.1 as usize {
        return Ok(pixels);
    }
    let mut clipped = Vec::with_capacity(valid.0 as usize * valid.1 as usize);
    for row in pixels.chunks_exact(width).take(valid.1 as usize) {
        clipped.extend_from_slice(&row[..valid.0 as usize]);
    }
    Ok(clipped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn context() -> ReadContext {
        ReadContext {
            resolution_m: None,
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: RasterBounds {
                west: -123.,
                east: -122.,
                south: 47.,
                north: 48.,
            },
        }
    }

    fn blob() -> Vec<u8> {
        ::lerc::encode(
            &[12.5f32, 90., -9999., 8.],
            Some(&[1, 0, 1, 1]),
            2,
            2,
            1,
            1,
            1,
            0.,
        )
        .unwrap()
    }

    fn tiff(blob: &[u8], compression: u32) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        {
            let mut encoder = tiff::encoder::TiffEncoder::new(&mut bytes).unwrap();
            let mut image = encoder.image_directory().unwrap();
            let offset = image.write_data(blob).unwrap();
            for (tag, value) in [
                (Tag::ImageWidth, 2u32),
                (Tag::ImageLength, 2),
                (Tag::RowsPerStrip, 2),
                (Tag::StripOffsets, offset as u32),
                (Tag::StripByteCounts, blob.len() as u32),
            ] {
                image.write_tag(tag, value).unwrap();
            }
            for (tag, value) in [
                (Tag::BitsPerSample, 32u16),
                (Tag::SampleFormat, 3),
                (Tag::SamplesPerPixel, 1),
                (Tag::PhotometricInterpretation, 1),
                (Tag::Compression, 34887),
            ] {
                image.write_tag(tag, value).unwrap();
            }
            image
                .write_tag(Tag::Unknown(50674), &[4u32, compression][..])
                .unwrap();
            image
                .write_tag(Tag::ModelPixelScaleTag, &[0.001, 0.001, 0.][..])
                .unwrap();
            image
                .write_tag(Tag::ModelTiepointTag, &[0., 0., 0., -123., 48., 0.][..])
                .unwrap();
            image
                .write_tag(
                    Tag::GeoKeyDirectoryTag,
                    &[
                        1u16, 1, 0, 5, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326, 4099, 0, 1,
                        9001, 4096, 0, 1, 5703,
                    ][..],
                )
                .unwrap();
            image.write_tag(Tag::GdalNodata, "-9999").unwrap();
            image.finish().unwrap();
        }
        bytes.into_inner()
    }

    #[test]
    fn real_lerc_tiff_preserves_numeric_values_mask_and_nodata_in_all_wrappers() {
        let blob = blob();
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zlib.write_all(&blob).unwrap();
        for (compression, encoded) in [
            (0, blob.clone()),
            (1, zlib.finish().unwrap()),
            (2, zstd::stream::encode_all(Cursor::new(blob), 1).unwrap()),
        ] {
            let mut reader = NumericTiff::open(
                Cursor::new(tiff(&encoded, compression)),
                &AssetSpec::new("https://example.invalid/lerc.tif"),
            )
            .unwrap();
            let ctx = context();
            assert_eq!(reader.sample_pixel(0, 0, &ctx).unwrap(), Some(12.5));
            assert_eq!(reader.sample_pixel(1, 0, &ctx).unwrap(), None);
            assert_eq!(reader.sample_pixel(0, 1, &ctx).unwrap(), None);
            assert_eq!(reader.sample_pixel(1, 1, &ctx).unwrap(), Some(8.));
        }
    }

    #[test]
    fn lerc_rejects_oversized_conflicting_and_truncated_headers_before_native_decode() {
        let blob = blob();
        assert!(decode_blob(&blob, (2, 2), (2, 2), 5, None, 1., &context()).is_err());
        assert!(decode_blob(&blob, (1, 2), (1, 2), 6, None, 1., &context()).is_err());
        assert!(
            decode_blob(
                &blob[..blob.len() - 1],
                (2, 2),
                (2, 2),
                6,
                None,
                1.,
                &context()
            )
            .is_err()
        );
        let mut huge = blob.clone();
        huge[14..18].copy_from_slice(&i32::MAX.to_le_bytes());
        huge[18..22].copy_from_slice(&i32::MAX.to_le_bytes());
        assert!(decode_blob(&huge, (u32::MAX, u32::MAX), (2, 2), 6, None, 1., &context()).is_err());
    }

    #[test]
    fn lerc_rejects_impossible_edge_windows_before_allocating() {
        let bytes = blob();
        for size in [(0, 1), (1, 0), (u32::MAX, 1), (1, u32::MAX)] {
            assert!(header(&bytes, (2, 2), size, 6).is_err());
        }
    }

    #[test]
    fn lerc_padded_edge_tiles_are_clipped_by_row() {
        let values = decode_blob(&blob(), (2, 2), (1, 2), 6, Some(-9999.), 1., &context()).unwrap();
        assert_eq!(values.len(), 2);
        assert_eq!(values[0], 12.5);
        assert!(values[1].is_nan());
    }
}
