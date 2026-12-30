//! Shared GeoTIFF decoding for the 3DEP and GLO-30 providers.
//!
//! Reads the file's own georeferencing (ModelTiepoint + ModelPixelScale)
//! instead of trusting the bounds the tile was requested with, falling back to
//! the nominal bounds when the tags are missing or nonsensical.

use super::blob;
use super::{RasterBounds, TerrainTile, sanitize_elevation_f32, sanitize_elevation_i64};
use rayon::prelude::*;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use tiff::ColorType;
use tiff::decoder::{ChunkType, Decoder, DecodingResult};
use tiff::tags::{ByteOrder, Tag};

// A 1-degree USGS bulk raster needs about 467 MB; retain the existing 2 GiB
// TIFF budget for both the envelope and the decoder's raster allocations.
const MAX_GEOTIFF_BYTES: usize = blob::MAX_BLOB_BYTES;
const SCENE_DENSE_PIXELS: usize = 10_000_000;
const SCENE_BLOCK_BYTES: usize = 8 * 1024 * 1024;

/// Open a standalone display raster. The provider's analytical store always
/// keeps its own full-resolution data. Read only the chunks the mesh samples.
pub(super) fn load_scene_tile(
    path: &Path,
    nominal_bounds: RasterBounds,
    spacing_m: f64,
) -> Option<TerrainTile> {
    let file = std::fs::File::open(path).ok()?;
    let file_size = file.metadata().ok()?.len();
    if file_size > MAX_GEOTIFF_BYTES as u64 {
        return None;
    }
    let mut limits = tiff::decoder::Limits::default();
    limits.decoding_buffer_size = SCENE_DENSE_PIXELS * size_of::<f64>();
    limits.intermediate_buffer_size = SCENE_BLOCK_BYTES;
    let mut decoder = Decoder::new(BufReader::new(&file))
        .ok()?
        .with_limits(limits);
    let (width, height) = decoder.dimensions().ok()?;
    let bounds = georeferenced_bounds(&mut decoder, width, height, nominal_bounds, "3D terrain")?;
    let nodata = extract_nodata(&mut decoder);
    let mut plan = FastDecodePlan::from_decoder(&mut decoder, width, height, file_size)
        .filter(scene_block_plan_fits);
    if plan.is_none()
        && (width as usize).checked_mul(height as usize)? <= SCENE_DENSE_PIXELS
        && matches!(decoder.colortype(), Ok(ColorType::Gray(_)))
        && let Ok(data) = decode_via_tiff_crate(&mut decoder, nodata)
    {
        crate::engine::disk_cache::touch(path);
        return Some(TerrainTile {
            bounds,
            width: width as usize,
            height: height as usize,
            storage: super::TerrainStorage::Dense(data),
        });
    }

    // Use the coarsest genuine georeferenced pyramid level still finer than
    // half the mesh spacing. A degree of latitude bounds the metres per pixel
    // in either direction, including at the equator.
    let minimum_width = (bounds.east - bounds.west) * 222_640.0 / spacing_m;
    let minimum_height = (bounds.north - bounds.south) * 222_640.0 / spacing_m;
    for _ in 0..8 {
        if !decoder.more_images() || decoder.next_image().is_err() {
            break;
        }
        let Ok((w, h)) = decoder.dimensions() else {
            break;
        };
        if f64::from(w) < minimum_width || f64::from(h) < minimum_height {
            break;
        }
        if w < width
            && h < height
            && decoder
                .find_tag_unsigned::<u32>(Tag::NewSubfileType)
                .ok()
                .flatten()
                == Some(1)
            && (f64::from(w) * f64::from(height) - f64::from(h) * f64::from(width)).abs()
                <= f64::from(width.max(height))
            && let Some(overview) = FastDecodePlan::from_decoder(&mut decoder, w, h, file_size)
                .filter(scene_block_plan_fits)
        {
            plan = Some(overview);
        }
    }
    drop(decoder);
    let plan = plan?;
    let (width, height) = (plan.width, plan.height);
    let raster = std::sync::Arc::new(TiledRaster::new(file, nodata, plan));
    raster.register_budget();
    crate::engine::disk_cache::touch(path);
    Some(TerrainTile {
        bounds,
        width,
        height,
        storage: super::TerrainStorage::Tiled(raster),
    })
}

fn scene_block_plan_fits(plan: &FastDecodePlan) -> bool {
    plan.max_chunk_decomp_bytes <= SCENE_BLOCK_BYTES
        && plan.chunk_width * plan.chunk_height <= SCENE_BLOCK_BYTES / size_of::<f32>()
        && plan
            .byte_counts
            .iter()
            .all(|&count| count <= SCENE_BLOCK_BYTES as u64)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FastSampleFormat {
    U8,
    U16,
    U32,
    I8,
    I16,
    I32,
    F32,
    F64,
}

impl FastSampleFormat {
    #[inline(always)]
    const fn bytes_per_sample(self) -> usize {
        match self {
            Self::U8 | Self::I8 => 1,
            Self::U16 | Self::I16 => 2,
            Self::U32 | Self::I32 | Self::F32 => 4,
            Self::F64 => 8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FastCompression {
    None,
    Lzw,
    Deflate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FastPredictor {
    None,
    Horizontal,
    FloatingPoint,
}

struct FastDecodePlan {
    is_tiled: bool,
    width: usize,
    height: usize,
    chunk_width: usize,
    chunk_height: usize,
    chunks_across: usize,
    chunks_down: usize,
    chunk_row_bytes: usize,
    max_chunk_decomp_bytes: usize,
    byte_order: ByteOrder,
    sample_format: FastSampleFormat,
    compression: FastCompression,
    predictor: FastPredictor,
    offsets: Vec<u64>,
    byte_counts: Vec<u64>,
}

/// Disjoint column-tile writer into a single tile-row band (`valid_rows * width` floats).
///
/// Each tile `cx` in `0..chunks_across` writes exclusively to columns
/// `[cx * chunk_width .. (cx * chunk_width + valid_cols)]` of each row `r in 0..valid_rows`.
#[derive(Clone, Copy)]
struct DisjointRowBand {
    ptr: *mut std::mem::MaybeUninit<f32>,
    len: usize,
    width: usize,
    chunk_width: usize,
}

// SAFETY: Concurrent callers use strictly distinct `cx` indices, whose column intervals
// `[cx * chunk_width .. cx * chunk_width + valid_cols)` are non-overlapping within every row.
unsafe impl Send for DisjointRowBand {}
unsafe impl Sync for DisjointRowBand {}

impl DisjointRowBand {
    #[inline(always)]
    fn new(row_band: &mut [std::mem::MaybeUninit<f32>], width: usize, chunk_width: usize) -> Self {
        Self {
            ptr: row_band.as_mut_ptr(),
            len: row_band.len(),
            width,
            chunk_width,
        }
    }

    /// # Safety
    /// Caller must ensure no other thread concurrently accesses the same `(cx, r)` pair.
    #[inline(always)]
    unsafe fn row_slice_mut(
        &mut self,
        cx: usize,
        r: usize,
        valid_cols: usize,
    ) -> &mut [std::mem::MaybeUninit<f32>] {
        let col_start = cx * self.chunk_width;
        debug_assert!(col_start + valid_cols <= self.width);
        let dst_start = r * self.width + col_start;
        debug_assert!(dst_start + valid_cols <= self.len);
        // SAFETY: validated edge widths keep the slice within this live band.
        // The caller assigns a single writer to these columns until Rayon joins.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.add(dst_start), valid_cols) }
    }
}

struct TileDecompState {
    decomp_buf: Vec<u8>,
    lzw: Option<weezl::decode::Decoder>,
    deflate: Option<flate2::Decompress>,
}

impl TileDecompState {
    fn new(compression: FastCompression, _max_chunk_decomp_bytes: usize) -> Result<Self, String> {
        let decomp_buf = Vec::new();
        let lzw = matches!(compression, FastCompression::Lzw).then(|| {
            weezl::decode::Configuration::with_tiff_size_switch(weezl::BitOrder::Msb, 8)
                .with_yield_on_full_buffer(true)
                .build()
        });
        let deflate =
            matches!(compression, FastCompression::Deflate).then(|| flate2::Decompress::new(true));
        Ok(Self {
            decomp_buf,
            lzw,
            deflate,
        })
    }
}

#[inline(always)]
fn sum_bytes_u8(bytes: &[u8]) -> u8 {
    let mut acc: u8 = 0;
    let chunks = bytes.len() / 8;
    let mut i = 0;
    while i < chunks {
        let batch_end = (i + 64).min(chunks);
        let mut lanes: u64 = 0;
        while i < batch_end {
            let base = i * 8;
            let w = u64::from_ne_bytes([
                bytes[base],
                bytes[base + 1],
                bytes[base + 2],
                bytes[base + 3],
                bytes[base + 4],
                bytes[base + 5],
                bytes[base + 6],
                bytes[base + 7],
            ]);
            lanes += (w & 0x00FF_00FF_00FF_00FF) + ((w >> 8) & 0x00FF_00FF_00FF_00FF);
            i += 1;
        }
        let s = (lanes as u8)
            .wrapping_add((lanes >> 16) as u8)
            .wrapping_add((lanes >> 32) as u8)
            .wrapping_add((lanes >> 48) as u8);
        acc = acc.wrapping_add(s);
    }
    let mut rem = chunks * 8;
    while rem < bytes.len() {
        acc = acc.wrapping_add(bytes[rem]);
        rem += 1;
    }
    acc
}

#[inline(always)]
fn apply_nodata(value: f32, nodata: Option<f32>) -> f32 {
    if nodata == Some(value) {
        f32::NAN
    } else {
        value
    }
}

#[inline(always)]
fn sanitize_with_nodata_f32(value: f32, nodata: Option<f32>) -> f32 {
    apply_nodata(sanitize_elevation_f32(value), nodata)
}

#[inline(always)]
fn sanitize_with_nodata_i64(value: i64, nodata: Option<f32>) -> f32 {
    apply_nodata(sanitize_elevation_i64(value), nodata)
}

fn read_scalar_u16_tag(decoder: &mut Decoder<impl Read + Seek>, tag: Tag) -> Option<u16> {
    if let Ok(Some(value)) = decoder.find_tag_unsigned::<u16>(tag) {
        return Some(value);
    }
    decoder.get_tag_u16_vec(tag).ok()?.first().copied()
}

impl FastDecodePlan {
    fn from_decoder(
        decoder: &mut Decoder<impl Read + Seek>,
        width: u32,
        height: u32,
        source_len: u64,
    ) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let width_usize = width as usize;
        let height_usize = height as usize;
        let expected_len = width_usize.checked_mul(height_usize)?;
        let total_output_bytes = expected_len.checked_mul(core::mem::size_of::<f32>())?;
        if total_output_bytes > MAX_GEOTIFF_BYTES {
            return None;
        }

        let ColorType::Gray(bits_per_sample) = decoder.colortype().ok()? else {
            return None;
        };
        let photometric = read_scalar_u16_tag(decoder, Tag::PhotometricInterpretation).unwrap_or(1);
        if photometric != 1 {
            // WhiteIsZero or non-standard photometric interpretation: use fallback.
            return None;
        }
        let samples_per_pixel = read_scalar_u16_tag(decoder, Tag::SamplesPerPixel).unwrap_or(1);
        if samples_per_pixel != 1 {
            return None;
        }
        if decoder.find_tag(Tag::ExtraSamples).ok()?.is_some() {
            return None;
        }
        let planar_config = read_scalar_u16_tag(decoder, Tag::PlanarConfiguration).unwrap_or(1);
        if planar_config != 1 {
            return None;
        }

        let sample_format_tag = read_scalar_u16_tag(decoder, Tag::SampleFormat).unwrap_or(1);
        let sample_format = match (sample_format_tag, bits_per_sample) {
            (1, 8) => FastSampleFormat::U8,
            (1, 16) => FastSampleFormat::U16,
            (1, 32) => FastSampleFormat::U32,
            (2, 8) => FastSampleFormat::I8,
            (2, 16) => FastSampleFormat::I16,
            (2, 32) => FastSampleFormat::I32,
            (3, 32) => FastSampleFormat::F32,
            (3, 64) => FastSampleFormat::F64,
            _ => return None,
        };

        let compression_tag = read_scalar_u16_tag(decoder, Tag::Compression).unwrap_or(1);
        let compression = match compression_tag {
            1 => FastCompression::None,
            5 => FastCompression::Lzw,
            8 | 32946 => FastCompression::Deflate,
            _ => return None,
        };

        let predictor_tag = read_scalar_u16_tag(decoder, Tag::Predictor).unwrap_or(1);
        let predictor = match predictor_tag {
            1 => FastPredictor::None,
            2 => FastPredictor::Horizontal,
            3 if matches!(sample_format, FastSampleFormat::F32 | FastSampleFormat::F64) => {
                FastPredictor::FloatingPoint
            }
            _ => return None,
        };

        let chunk_type = decoder.get_chunk_type();
        let is_tiled = matches!(chunk_type, ChunkType::Tile);
        let (chunk_width, chunk_height, offsets, byte_counts) = match chunk_type {
            ChunkType::Tile => {
                let tw = decoder.get_tag_unsigned::<u32>(Tag::TileWidth).ok()?;
                let tl = decoder.get_tag_unsigned::<u32>(Tag::TileLength).ok()?;
                if tw == 0 || tl == 0 {
                    return None;
                }
                let offsets = decoder.get_tag_u64_vec(Tag::TileOffsets).ok()?;
                let byte_counts = decoder.get_tag_u64_vec(Tag::TileByteCounts).ok()?;
                (tw as usize, tl as usize, offsets, byte_counts)
            }
            ChunkType::Strip => {
                let rps = decoder
                    .find_tag_unsigned::<u32>(Tag::RowsPerStrip)
                    .ok()?
                    .unwrap_or(height);
                if rps == 0 {
                    return None;
                }
                let chunk_height = rps.min(height) as usize;
                let offsets = decoder.get_tag_u64_vec(Tag::StripOffsets).ok()?;
                let byte_counts = decoder.get_tag_u64_vec(Tag::StripByteCounts).ok()?;
                (width_usize, chunk_height, offsets, byte_counts)
            }
        };

        let chunks_across = width_usize.div_ceil(chunk_width);
        let chunks_down = height_usize.div_ceil(chunk_height);
        let num_chunks = chunks_across.checked_mul(chunks_down)?;
        if offsets.len() < num_chunks || byte_counts.len() < num_chunks {
            return None;
        }

        let bytes_per_sample = sample_format.bytes_per_sample();
        let chunk_row_bytes = chunk_width.checked_mul(bytes_per_sample)?;
        let max_chunk_decomp_bytes = chunk_row_bytes.checked_mul(chunk_height)?;
        if max_chunk_decomp_bytes > MAX_GEOTIFF_BYTES {
            return None;
        }

        for idx in 0..num_chunks {
            let offset = offsets[idx];
            let count = byte_counts[idx];
            if count > MAX_GEOTIFF_BYTES as u64 {
                return None;
            }
            let end = offset.checked_add(count)?;
            if end > source_len {
                return None;
            }
            if matches!(compression, FastCompression::None) {
                let cy = idx / chunks_across;
                let valid_rows = (height_usize - cy * chunk_height).min(chunk_height);
                let needed_bytes = valid_rows.checked_mul(chunk_row_bytes)?;
                if (count as usize) < needed_bytes {
                    return None;
                }
            }
        }

        Some(Self {
            is_tiled,
            width: width_usize,
            height: height_usize,
            chunk_width,
            chunk_height,
            chunks_across,
            chunks_down,
            chunk_row_bytes,
            max_chunk_decomp_bytes,
            byte_order: decoder.byte_order(),
            sample_format,
            compression,
            predictor,
            offsets,
            byte_counts,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Reuse worker-owned decoder scratch while passing the validated chunk extents separately"
    )]
    fn decode_single_chunk(
        &self,
        cx: usize,
        cy: usize,
        compressed: &[u8],
        decomp_buf: &mut Vec<u8>,
        lzw: &mut Option<weezl::decode::Decoder>,
        deflate: &mut Option<flate2::Decompress>,
        nodata: Option<f32>,
        out: &mut [std::mem::MaybeUninit<f32>],
    ) -> Result<(), String> {
        let valid_rows = (self.height - cy * self.chunk_height).min(self.chunk_height);
        let valid_cols = (self.width - cx * self.chunk_width).min(self.chunk_width);
        let needed_bytes = valid_rows * self.chunk_row_bytes;
        if !matches!(self.compression, FastCompression::None) && decomp_buf.len() < needed_bytes {
            decomp_buf
                .try_reserve(needed_bytes - decomp_buf.len())
                .map_err(|e| e.to_string())?;
            decomp_buf.resize(needed_bytes, 0);
        }
        match self.compression {
            FastCompression::None => {}
            FastCompression::Lzw => {
                if lzw.is_none() {
                    *lzw = Some(
                        weezl::decode::Configuration::with_tiff_size_switch(
                            weezl::BitOrder::Msb,
                            8,
                        )
                        .with_yield_on_full_buffer(true)
                        .build(),
                    );
                }
            }
            FastCompression::Deflate => {
                if deflate.is_none() {
                    *deflate = Some(flate2::Decompress::new(true));
                }
            }
        }
        let disjoint_band = DisjointRowBand::new(out, valid_cols, valid_cols);
        self.decode_chunk_unbudgeted(
            decomp_buf,
            lzw.as_mut(),
            deflate.as_mut(),
            compressed,
            needed_bytes,
            valid_rows,
            valid_cols,
            0,
            disjoint_band,
            nodata,
        )
    }

    fn allocate_uninit_output(&self) -> Result<Vec<f32>, String> {
        let len = self.width * self.height;
        let mut data = Vec::new();
        data.try_reserve_exact(len).map_err(|e| e.to_string())?;
        Ok(data)
    }

    fn decode_from_bytes(&self, bytes: &[u8], nodata: Option<f32>) -> Result<Vec<f32>, String> {
        let len = self.width * self.height;
        let mut data = self.allocate_uninit_output()?;
        let row_band_floats = self.width * self.chunk_height;

        data.spare_capacity_mut()[..len]
            .par_chunks_mut(row_band_floats)
            .enumerate()
            .try_for_each(|(cy, row_band)| -> Result<(), String> {
                let valid_rows = row_band.len() / self.width;
                let needed_bytes = valid_rows * self.chunk_row_bytes;
                let row_chunk_base = cy * self.chunks_across;
                let disjoint_band = DisjointRowBand::new(row_band, self.width, self.chunk_width);

                (0..self.chunks_across).into_par_iter().try_for_each_init(
                    || TileDecompState::new(self.compression, self.max_chunk_decomp_bytes),
                    |tile_state, cx| -> Result<(), String> {
                        let tile_state = tile_state.as_mut().map_err(|e| e.clone())?;
                        let chunk_idx = row_chunk_base + cx;
                        let offset = self.offsets[chunk_idx] as usize;
                        let count = self.byte_counts[chunk_idx] as usize;
                        let compressed = &bytes[offset..offset + count];
                        let col_start = cx * self.chunk_width;
                        let valid_cols = (self.width - col_start).min(self.chunk_width);

                        self.decode_chunk_into_disjoint_band(
                            &mut tile_state.decomp_buf,
                            tile_state.lzw.as_mut(),
                            tile_state.deflate.as_mut(),
                            compressed,
                            needed_bytes,
                            valid_rows,
                            valid_cols,
                            cx,
                            disjoint_band,
                            nodata,
                        )
                    },
                )
            })?;

        // SAFETY: Every row band `cy` and column chunk `cx` succeeded and initialized its
        // disjoint `valid_rows * valid_cols` slice covering `0..len`.
        unsafe {
            data.set_len(len);
        }
        Ok(data)
    }

    fn decode_from_file(
        &self,
        file: &std::fs::File,
        nodata: Option<f32>,
    ) -> Result<Vec<f32>, String> {
        self.decode_from_reader(
            &|buf, offset| block_cache::read_exact_at(file, buf, offset),
            nodata,
        )
    }

    // File input is allocated only after admission to the combined scratch
    // allowance. Keep this fallback sequential: parallelism belongs in the
    // independently cached native-block path, not in retained band buffers.
    fn decode_from_reader(
        &self,
        read: &(impl Fn(&mut [u8], u64) -> std::io::Result<()> + Sync),
        nodata: Option<f32>,
    ) -> Result<Vec<f32>, String> {
        let len = self.width * self.height;
        let mut data = self.allocate_uninit_output()?;
        for cy in 0..self.chunks_down {
            let valid_rows = (self.height - cy * self.chunk_height).min(self.chunk_height);
            let needed_bytes = valid_rows * self.chunk_row_bytes;
            let row_start = cy * self.chunk_height * self.width;
            let row_end = row_start + valid_rows * self.width;
            for cx in 0..self.chunks_across {
                let index = cy * self.chunks_across + cx;
                let count = usize::try_from(self.byte_counts[index]).map_err(|e| e.to_string())?;
                let bytes = self.chunk_scratch_bytes(count, needed_bytes)?;
                let _permit = block_cache::ScratchPermit::acquire(bytes, &|| {
                    crate::engine::download_tracker::current_task_active()
                })
                .map_err(|e| e.to_string())?;
                // Declaration order ensures input and codecs are freed before
                // the permit is returned, including on I/O/decode failure.
                let mut state = TileDecompState::new(self.compression, needed_bytes)?;
                let mut input = Vec::new();
                input.try_reserve_exact(count).map_err(|e| e.to_string())?;
                input.resize(count, 0);
                read(&mut input, self.offsets[index]).map_err(|e| e.to_string())?;
                if !crate::engine::download_tracker::current_task_active() {
                    return Err("terrain request canceled".into());
                }
                let row_band = &mut data.spare_capacity_mut()[row_start..row_end];
                let disjoint_band = DisjointRowBand::new(row_band, self.width, self.chunk_width);
                let valid_cols = (self.width - cx * self.chunk_width).min(self.chunk_width);
                self.decode_chunk_unbudgeted(
                    &mut state.decomp_buf,
                    state.lzw.as_mut(),
                    state.deflate.as_mut(),
                    &input,
                    needed_bytes,
                    valid_rows,
                    valid_cols,
                    cx,
                    disjoint_band,
                    nodata,
                )?;
            }
        }
        // SAFETY: Every row and column chunk completed and initialized its
        // disjoint output region; failed decodes return while Vec length is 0.
        unsafe {
            data.set_len(len);
        }
        Ok(data)
    }

    fn chunk_scratch_bytes(
        &self,
        compressed_len: usize,
        needed_bytes: usize,
    ) -> Result<usize, String> {
        let decomp = if matches!(self.compression, FastCompression::None) {
            0
        } else {
            needed_bytes
        };
        if compressed_len > 64 * 1024 * 1024 || decomp > 64 * 1024 * 1024 {
            return Err("TIFF block exceeds 64 MiB decoding limit".into());
        }
        Ok(compressed_len + decomp + 2 * 1024 * 1024)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Reuse worker-owned decoder scratch while passing the validated chunk extents separately"
    )]
    fn decode_chunk_into_disjoint_band(
        &self,
        decomp_buf: &mut Vec<u8>,
        lzw: Option<&mut weezl::decode::Decoder>,
        deflate: Option<&mut flate2::Decompress>,
        compressed: &[u8],
        needed_bytes: usize,
        valid_rows: usize,
        valid_cols: usize,
        cx: usize,
        disjoint_band: DisjointRowBand,
        nodata: Option<f32>,
    ) -> Result<(), String> {
        let bytes = self.chunk_scratch_bytes(compressed.len(), needed_bytes)?;
        let _permit = block_cache::ScratchPermit::acquire(bytes, &|| {
            crate::engine::download_tracker::current_task_active()
        })
        .map_err(|e| e.to_string())?;
        // Keep scratch scoped to its permit; per-worker state must not retain it afterward.
        let mut scoped = std::mem::take(decomp_buf);
        self.decode_chunk_unbudgeted(
            &mut scoped,
            lzw,
            deflate,
            compressed,
            needed_bytes,
            valid_rows,
            valid_cols,
            cx,
            disjoint_band,
            nodata,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Reuse worker-owned decoder scratch while passing the validated chunk extents separately"
    )]
    #[inline]
    fn decode_chunk_unbudgeted(
        &self,
        decomp_buf: &mut Vec<u8>,
        lzw: Option<&mut weezl::decode::Decoder>,
        deflate: Option<&mut flate2::Decompress>,
        compressed: &[u8],
        needed_bytes: usize,
        valid_rows: usize,
        valid_cols: usize,
        cx: usize,
        mut disjoint_band: DisjointRowBand,
        nodata: Option<f32>,
    ) -> Result<(), String> {
        // Allocate only the rows actually needed, never a corrupt tile's padded height.
        if !matches!(self.compression, FastCompression::None) && decomp_buf.len() < needed_bytes {
            decomp_buf
                .try_reserve_exact(needed_bytes - decomp_buf.len())
                .map_err(|e| e.to_string())?;
            decomp_buf.resize(needed_bytes, 0);
        }
        let raw_chunk: &[u8] = match self.compression {
            FastCompression::None => {
                if compressed.len() < needed_bytes {
                    return Err("uncompressed chunk shorter than expected".to_string());
                }
                &compressed[..needed_bytes]
            }
            FastCompression::Lzw => {
                let buf = &mut decomp_buf[..needed_bytes];
                decompress_lzw_into(lzw.ok_or("missing LZW decoder")?, compressed, buf)?;
                buf
            }
            FastCompression::Deflate => {
                let buf = &mut decomp_buf[..needed_bytes];
                decompress_deflate_into(
                    deflate.ok_or("missing Deflate decoder")?,
                    compressed,
                    buf,
                )?;
                buf
            }
        };

        for r in 0..valid_rows {
            let row_bytes = &raw_chunk[r * self.chunk_row_bytes..(r + 1) * self.chunk_row_bytes];
            // SAFETY: Each concurrent task in a row band owns a unique `cx` in `0..chunks_across`
            // and iterates over `r in 0..valid_rows`, so `(cx, r)` is never aliased.
            let out_row = unsafe { disjoint_band.row_slice_mut(cx, r, valid_cols) };
            self.decode_predicted_row(row_bytes, out_row, nodata)?;
        }
        Ok(())
    }

    #[inline]
    fn decode_predicted_row(
        &self,
        row_bytes: &[u8],
        out_row: &mut [std::mem::MaybeUninit<f32>],
        nodata: Option<f32>,
    ) -> Result<(), String> {
        // Protect the vectorized predictor reads even if a caller supplies a short row.
        if self
            .chunk_width
            .checked_mul(self.sample_format.bytes_per_sample())
            != Some(row_bytes.len())
            || out_row.len() > self.chunk_width
        {
            return Err("invalid TIFF predictor row length".into());
        }
        let nodata_val = nodata.unwrap_or(f32::NAN);
        match self.predictor {
            FastPredictor::None => self.decode_unpredicted_row(row_bytes, out_row, nodata),
            FastPredictor::FloatingPoint => {
                let valid_cols = out_row.len();
                let stride = self.chunk_width;
                match self.sample_format {
                    FastSampleFormat::F32 => {
                        let (p0, rest) = row_bytes.split_at(stride);
                        let (p1, rest) = rest.split_at(stride);
                        let (p2, p3) = rest.split_at(stride);
                        let mut acc0: u8 = 0;
                        let mut acc1: u8 = sum_bytes_u8(p0);
                        let mut acc2: u8 = acc1.wrapping_add(sum_bytes_u8(p1));
                        let mut acc3: u8 = acc2.wrapping_add(sum_bytes_u8(p2));
                        let p0_ptr = p0.as_ptr();
                        let p1_ptr = p1.as_ptr();
                        let p2_ptr = p2.as_ptr();
                        let p3_ptr = p3.as_ptr();
                        let out_ptr = out_row.as_mut_ptr().cast::<f32>();
                        let mut x = 0;
                        while x + 4 <= valid_cols {
                            // SAFETY: `x + 4 <= valid_cols <= stride` and `out_row.len() == valid_cols`.
                            unsafe {
                                let w0 = p0_ptr.add(x).cast::<u32>().read_unaligned().to_le();
                                let w1 = p1_ptr.add(x).cast::<u32>().read_unaligned().to_le();
                                let w2 = p2_ptr.add(x).cast::<u32>().read_unaligned().to_le();
                                let w3 = p3_ptr.add(x).cast::<u32>().read_unaligned().to_le();

                                acc0 = acc0.wrapping_add(w0 as u8);
                                acc1 = acc1.wrapping_add(w1 as u8);
                                acc2 = acc2.wrapping_add(w2 as u8);
                                acc3 = acc3.wrapping_add(w3 as u8);
                                let raw0 = f32::from_bits(
                                    ((acc0 as u32) << 24)
                                        | ((acc1 as u32) << 16)
                                        | ((acc2 as u32) << 8)
                                        | (acc3 as u32),
                                );
                                out_ptr.add(x).write(
                                    if raw0 > -1.0e6 && raw0 < 1.0e7 && raw0 != nodata_val {
                                        raw0
                                    } else {
                                        f32::NAN
                                    },
                                );

                                acc0 = acc0.wrapping_add((w0 >> 8) as u8);
                                acc1 = acc1.wrapping_add((w1 >> 8) as u8);
                                acc2 = acc2.wrapping_add((w2 >> 8) as u8);
                                acc3 = acc3.wrapping_add((w3 >> 8) as u8);
                                let raw1 = f32::from_bits(
                                    ((acc0 as u32) << 24)
                                        | ((acc1 as u32) << 16)
                                        | ((acc2 as u32) << 8)
                                        | (acc3 as u32),
                                );
                                out_ptr.add(x + 1).write(
                                    if raw1 > -1.0e6 && raw1 < 1.0e7 && raw1 != nodata_val {
                                        raw1
                                    } else {
                                        f32::NAN
                                    },
                                );

                                acc0 = acc0.wrapping_add((w0 >> 16) as u8);
                                acc1 = acc1.wrapping_add((w1 >> 16) as u8);
                                acc2 = acc2.wrapping_add((w2 >> 16) as u8);
                                acc3 = acc3.wrapping_add((w3 >> 16) as u8);
                                let raw2 = f32::from_bits(
                                    ((acc0 as u32) << 24)
                                        | ((acc1 as u32) << 16)
                                        | ((acc2 as u32) << 8)
                                        | (acc3 as u32),
                                );
                                out_ptr.add(x + 2).write(
                                    if raw2 > -1.0e6 && raw2 < 1.0e7 && raw2 != nodata_val {
                                        raw2
                                    } else {
                                        f32::NAN
                                    },
                                );

                                acc0 = acc0.wrapping_add((w0 >> 24) as u8);
                                acc1 = acc1.wrapping_add((w1 >> 24) as u8);
                                acc2 = acc2.wrapping_add((w2 >> 24) as u8);
                                acc3 = acc3.wrapping_add((w3 >> 24) as u8);
                                let raw3 = f32::from_bits(
                                    ((acc0 as u32) << 24)
                                        | ((acc1 as u32) << 16)
                                        | ((acc2 as u32) << 8)
                                        | (acc3 as u32),
                                );
                                out_ptr.add(x + 3).write(
                                    if raw3 > -1.0e6 && raw3 < 1.0e7 && raw3 != nodata_val {
                                        raw3
                                    } else {
                                        f32::NAN
                                    },
                                );
                            }
                            x += 4;
                        }
                        while x < valid_cols {
                            // SAFETY: the same checked plane and output lengths as
                            // the four-wide loop cover the remaining scalar columns.
                            unsafe {
                                acc0 = acc0.wrapping_add(*p0_ptr.add(x));
                                acc1 = acc1.wrapping_add(*p1_ptr.add(x));
                                acc2 = acc2.wrapping_add(*p2_ptr.add(x));
                                acc3 = acc3.wrapping_add(*p3_ptr.add(x));
                                let bits = ((acc0 as u32) << 24)
                                    | ((acc1 as u32) << 16)
                                    | ((acc2 as u32) << 8)
                                    | (acc3 as u32);
                                let raw = f32::from_bits(bits);
                                out_ptr.add(x).write(
                                    if raw > -1.0e6 && raw < 1.0e7 && raw != nodata_val {
                                        raw
                                    } else {
                                        f32::NAN
                                    },
                                );
                            }
                            x += 1;
                        }
                    }
                    FastSampleFormat::F64 => {
                        let (p0, rest) = row_bytes.split_at(stride);
                        let (p1, rest) = rest.split_at(stride);
                        let (p2, rest) = rest.split_at(stride);
                        let (p3, rest) = rest.split_at(stride);
                        let (p4, rest) = rest.split_at(stride);
                        let (p5, rest) = rest.split_at(stride);
                        let (p6, p7) = rest.split_at(stride);
                        let mut acc0: u8 = 0;
                        let mut acc1: u8 = sum_bytes_u8(p0);
                        let mut acc2: u8 = acc1.wrapping_add(sum_bytes_u8(p1));
                        let mut acc3: u8 = acc2.wrapping_add(sum_bytes_u8(p2));
                        let mut acc4: u8 = acc3.wrapping_add(sum_bytes_u8(p3));
                        let mut acc5: u8 = acc4.wrapping_add(sum_bytes_u8(p4));
                        let mut acc6: u8 = acc5.wrapping_add(sum_bytes_u8(p5));
                        let mut acc7: u8 = acc6.wrapping_add(sum_bytes_u8(p6));
                        let mut x = 0;
                        while x < valid_cols {
                            acc0 = acc0.wrapping_add(p0[x]);
                            acc1 = acc1.wrapping_add(p1[x]);
                            acc2 = acc2.wrapping_add(p2[x]);
                            acc3 = acc3.wrapping_add(p3[x]);
                            acc4 = acc4.wrapping_add(p4[x]);
                            acc5 = acc5.wrapping_add(p5[x]);
                            acc6 = acc6.wrapping_add(p6[x]);
                            acc7 = acc7.wrapping_add(p7[x]);
                            let raw = f64::from_bits(u64::from_be_bytes([
                                acc0, acc1, acc2, acc3, acc4, acc5, acc6, acc7,
                            ])) as f32;
                            out_row[x].write(if raw > -1.0e6 && raw < 1.0e7 && raw != nodata_val {
                                raw
                            } else {
                                f32::NAN
                            });
                            x += 1;
                        }
                    }
                    _ => return Err("invalid floating-point TIFF predictor type".into()),
                }
            }
            FastPredictor::Horizontal => {
                let valid_cols = out_row.len();
                let le = matches!(self.byte_order, ByteOrder::LittleEndian);
                match self.sample_format {
                    FastSampleFormat::U8 => {
                        let mut acc = 0u8;
                        let mut x = 0;
                        while x < valid_cols {
                            acc = acc.wrapping_add(row_bytes[x]);
                            out_row[x].write(apply_nodata(acc as f32, nodata));
                            x += 1;
                        }
                    }
                    FastSampleFormat::I8 => {
                        let mut acc = 0u8;
                        let mut x = 0;
                        while x < valid_cols {
                            acc = acc.wrapping_add(row_bytes[x]);
                            out_row[x].write(sanitize_with_nodata_i64((acc as i8) as i64, nodata));
                            x += 1;
                        }
                    }
                    FastSampleFormat::U16 => {
                        let mut acc = 0u16;
                        let mut x = 0;
                        while x < valid_cols {
                            let b = [row_bytes[x * 2], row_bytes[x * 2 + 1]];
                            let delta = if le {
                                u16::from_le_bytes(b)
                            } else {
                                u16::from_be_bytes(b)
                            };
                            acc = acc.wrapping_add(delta);
                            out_row[x].write(apply_nodata(acc as f32, nodata));
                            x += 1;
                        }
                    }
                    FastSampleFormat::I16 => {
                        let mut acc = 0u16;
                        let mut x = 0;
                        while x < valid_cols {
                            let b = [row_bytes[x * 2], row_bytes[x * 2 + 1]];
                            let delta = if le {
                                u16::from_le_bytes(b)
                            } else {
                                u16::from_be_bytes(b)
                            };
                            acc = acc.wrapping_add(delta);
                            out_row[x].write(sanitize_with_nodata_i64((acc as i16) as i64, nodata));
                            x += 1;
                        }
                    }
                    FastSampleFormat::U32 => {
                        let mut acc = 0u32;
                        let mut x = 0;
                        while x < valid_cols {
                            let base = x * 4;
                            let b = [
                                row_bytes[base],
                                row_bytes[base + 1],
                                row_bytes[base + 2],
                                row_bytes[base + 3],
                            ];
                            let delta = if le {
                                u32::from_le_bytes(b)
                            } else {
                                u32::from_be_bytes(b)
                            };
                            acc = acc.wrapping_add(delta);
                            out_row[x].write(apply_nodata(acc as f32, nodata));
                            x += 1;
                        }
                    }
                    FastSampleFormat::I32 => {
                        let mut acc = 0u32;
                        let mut x = 0;
                        while x < valid_cols {
                            let base = x * 4;
                            let b = [
                                row_bytes[base],
                                row_bytes[base + 1],
                                row_bytes[base + 2],
                                row_bytes[base + 3],
                            ];
                            let delta = if le {
                                u32::from_le_bytes(b)
                            } else {
                                u32::from_be_bytes(b)
                            };
                            acc = acc.wrapping_add(delta);
                            out_row[x].write(sanitize_with_nodata_i64((acc as i32) as i64, nodata));
                            x += 1;
                        }
                    }
                    FastSampleFormat::F32 => {
                        let mut acc = 0u32;
                        let mut x = 0;
                        while x < valid_cols {
                            let base = x * 4;
                            let b = [
                                row_bytes[base],
                                row_bytes[base + 1],
                                row_bytes[base + 2],
                                row_bytes[base + 3],
                            ];
                            let delta = if le {
                                u32::from_le_bytes(b)
                            } else {
                                u32::from_be_bytes(b)
                            };
                            acc = acc.wrapping_add(delta);
                            out_row[x].write(sanitize_with_nodata_f32(f32::from_bits(acc), nodata));
                            x += 1;
                        }
                    }
                    FastSampleFormat::F64 => {
                        let mut acc = 0u64;
                        let mut x = 0;
                        while x < valid_cols {
                            let base = x * 8;
                            let b = [
                                row_bytes[base],
                                row_bytes[base + 1],
                                row_bytes[base + 2],
                                row_bytes[base + 3],
                                row_bytes[base + 4],
                                row_bytes[base + 5],
                                row_bytes[base + 6],
                                row_bytes[base + 7],
                            ];
                            let delta = if le {
                                u64::from_le_bytes(b)
                            } else {
                                u64::from_be_bytes(b)
                            };
                            acc = acc.wrapping_add(delta);
                            out_row[x].write(sanitize_with_nodata_f32(
                                f64::from_bits(acc) as f32,
                                nodata,
                            ));
                            x += 1;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[inline]
    fn decode_unpredicted_row(
        &self,
        row_bytes: &[u8],
        out_row: &mut [std::mem::MaybeUninit<f32>],
        nodata: Option<f32>,
    ) {
        let valid_cols = out_row.len();
        let le = matches!(self.byte_order, ByteOrder::LittleEndian);
        match self.sample_format {
            FastSampleFormat::U8 => {
                let mut x = 0;
                while x < valid_cols {
                    out_row[x].write(apply_nodata(row_bytes[x] as f32, nodata));
                    x += 1;
                }
            }
            FastSampleFormat::I8 => {
                let mut x = 0;
                while x < valid_cols {
                    out_row[x].write(sanitize_with_nodata_i64(
                        (row_bytes[x] as i8) as i64,
                        nodata,
                    ));
                    x += 1;
                }
            }
            FastSampleFormat::U16 => {
                let mut x = 0;
                while x < valid_cols {
                    let b = [row_bytes[x * 2], row_bytes[x * 2 + 1]];
                    let v = if le {
                        u16::from_le_bytes(b)
                    } else {
                        u16::from_be_bytes(b)
                    };
                    out_row[x].write(apply_nodata(v as f32, nodata));
                    x += 1;
                }
            }
            FastSampleFormat::I16 => {
                let mut x = 0;
                while x < valid_cols {
                    let b = [row_bytes[x * 2], row_bytes[x * 2 + 1]];
                    let v = if le {
                        i16::from_le_bytes(b)
                    } else {
                        i16::from_be_bytes(b)
                    };
                    out_row[x].write(sanitize_with_nodata_i64(v as i64, nodata));
                    x += 1;
                }
            }
            FastSampleFormat::U32 => {
                let mut x = 0;
                while x < valid_cols {
                    let base = x * 4;
                    let b = [
                        row_bytes[base],
                        row_bytes[base + 1],
                        row_bytes[base + 2],
                        row_bytes[base + 3],
                    ];
                    let v = if le {
                        u32::from_le_bytes(b)
                    } else {
                        u32::from_be_bytes(b)
                    };
                    out_row[x].write(apply_nodata(v as f32, nodata));
                    x += 1;
                }
            }
            FastSampleFormat::I32 => {
                let mut x = 0;
                while x < valid_cols {
                    let base = x * 4;
                    let b = [
                        row_bytes[base],
                        row_bytes[base + 1],
                        row_bytes[base + 2],
                        row_bytes[base + 3],
                    ];
                    let v = if le {
                        i32::from_le_bytes(b)
                    } else {
                        i32::from_be_bytes(b)
                    };
                    out_row[x].write(sanitize_with_nodata_i64(v as i64, nodata));
                    x += 1;
                }
            }
            FastSampleFormat::F32 => {
                let mut x = 0;
                while x < valid_cols {
                    let base = x * 4;
                    let b = [
                        row_bytes[base],
                        row_bytes[base + 1],
                        row_bytes[base + 2],
                        row_bytes[base + 3],
                    ];
                    let v = if le {
                        f32::from_le_bytes(b)
                    } else {
                        f32::from_be_bytes(b)
                    };
                    out_row[x].write(sanitize_with_nodata_f32(v, nodata));
                    x += 1;
                }
            }
            FastSampleFormat::F64 => {
                let mut x = 0;
                while x < valid_cols {
                    let base = x * 8;
                    let b = [
                        row_bytes[base],
                        row_bytes[base + 1],
                        row_bytes[base + 2],
                        row_bytes[base + 3],
                        row_bytes[base + 4],
                        row_bytes[base + 5],
                        row_bytes[base + 6],
                        row_bytes[base + 7],
                    ];
                    let v = if le {
                        f64::from_le_bytes(b)
                    } else {
                        f64::from_be_bytes(b)
                    };
                    out_row[x].write(sanitize_with_nodata_f32(v as f32, nodata));
                    x += 1;
                }
            }
        }
    }
}

fn decompress_lzw_into(
    decoder: &mut weezl::decode::Decoder,
    compressed: &[u8],
    out: &mut [u8],
) -> Result<(), String> {
    decoder.reset();
    let mut in_pos = 0;
    let mut out_pos = 0;
    while out_pos < out.len() {
        let result = decoder.decode_bytes(&compressed[in_pos..], &mut out[out_pos..]);
        in_pos += result.consumed_in;
        out_pos += result.consumed_out;
        match result.status {
            Ok(weezl::LzwStatus::Ok) => {
                if result.consumed_in == 0 && result.consumed_out == 0 {
                    return Err("no LZW progress".to_string());
                }
            }
            Ok(weezl::LzwStatus::Done) => {
                if out_pos < out.len() {
                    return Err("LZW stream ended early".to_string());
                }
                break;
            }
            Ok(weezl::LzwStatus::NoProgress) => {
                return Err("no LZW end code found".to_string());
            }
            Err(err) => return Err(err.to_string()),
        }
    }
    Ok(())
}

fn decompress_deflate_into(
    decompressor: &mut flate2::Decompress,
    compressed: &[u8],
    out: &mut [u8],
) -> Result<(), String> {
    decompressor.reset(true);
    let mut in_pos = 0;
    let mut out_pos = 0;
    while out_pos < out.len() {
        let before_in = decompressor.total_in();
        let before_out = decompressor.total_out();
        let status = decompressor
            .decompress(
                &compressed[in_pos..],
                &mut out[out_pos..],
                flate2::FlushDecompress::None,
            )
            .map_err(|e| e.to_string())?;
        let consumed_in = (decompressor.total_in() - before_in) as usize;
        let consumed_out = (decompressor.total_out() - before_out) as usize;
        in_pos += consumed_in;
        out_pos += consumed_out;
        match status {
            flate2::Status::Ok => {
                if consumed_in == 0 && consumed_out == 0 {
                    return Err("no deflate progress".to_string());
                }
            }
            flate2::Status::StreamEnd => {
                if out_pos < out.len() {
                    return Err("deflate stream ended early".to_string());
                }
                break;
            }
            flate2::Status::BufError => {
                return Err("deflate buffer error".to_string());
            }
        }
    }
    Ok(())
}

/// True when `bytes` open with a TIFF header, so a cached HTML or JSON error
/// body is rejected before a decode is attempted.
///
/// Takes bytes rather than a path deliberately: a tile may be compressed at
/// rest, and reading it to check the header and then reading it again to
/// decode would unwrap a 40 MB raster twice on the path of every calculation.
fn has_tiff_magic(bytes: &[u8]) -> bool {
    matches!(bytes.get(..4), Some(b"II\x2a\x00" | b"MM\x00\x2a"))
}

/// Bounds from the GeoTIFF's own tags. Both USGS exportImage output and
/// Copernicus COGs are area-registered: the tiepoint maps raster corner (0,0)
/// to the outer NW corner of the coverage.
fn georeferenced_bounds(
    decoder: &mut Decoder<impl Read + Seek>,
    width: u32,
    height: u32,
    nominal: RasterBounds,
    label: &str,
) -> Option<RasterBounds> {
    let scale = decoder.get_tag_f64_vec(Tag::ModelPixelScaleTag).ok();
    let tiepoint = decoder.get_tag_f64_vec(Tag::ModelTiepointTag).ok();

    if let (Some(scale), Some(tie)) = (scale, tiepoint)
        && scale.len() >= 2
        && tie.len() >= 6
        && scale[0] > 0.0
        && scale[1] > 0.0
    {
        let west = tie[3] - tie[0] * scale[0];
        let north = tie[4] + tie[1] * scale[1];
        let east = west + scale[0] * width as f64;
        let south = north - scale[1] * height as f64;

        // The file should roughly agree with where we asked for the tile;
        // wild disagreement (more than 1 degree on either corner) means a
        // mislabeled or corrupt file.
        if (west - nominal.west).abs() < 1.0 && (north - nominal.north).abs() < 1.0 {
            return Some(RasterBounds {
                west,
                south,
                east,
                north,
            });
        }
        if crate::offline_verification::inspecting() {
            return None;
        }
        eprintln!(
            "[{}] GeoTIFF georeference ({:.5},{:.5}) disagrees with expected bounds ({:.5},{:.5}); using nominal bounds",
            label, west, north, nominal.west, nominal.north
        );
    }
    Some(nominal)
}

/// Decode a GeoTIFF elevation tile. Returns `None` if the file is not a valid
/// raster of the expected shape.
///
/// Elevations are metres in `f32`; non-finite or implausible values and the file's
/// declared NoData sentinel become NaN. Blocking disk read and decode (hundreds of
/// MB for bulk tiles), so call it from a worker.
pub fn load_geotiff_tile(
    path: &Path,
    nominal_bounds: RasterBounds,
    label: &str,
) -> Option<TerrainTile> {
    load_geotiff_tile_with_limit(path, nominal_bounds, label, MAX_GEOTIFF_BYTES)
}

fn extract_nodata(decoder: &mut Decoder<impl Read + Seek>) -> Option<f32> {
    decoder
        .get_tag_ascii_string(Tag::GdalNodata)
        .ok()
        .and_then(|value| {
            value
                .trim_matches(['\0', ' ', '\r', '\n', '\t'])
                .parse::<f64>()
                .ok()
        })
        .map(|value| value as f32)
}

fn configure_decoder_limits<R: Read + Seek>(decoder: Decoder<R>) -> Decoder<R> {
    // The crate's default 256 MiB decode limit rejects the ~467 MB rasters in
    // USGS 1° bulk tiles. Cap at 2 GiB so a corrupt header still can't demand
    // an absurd allocation.
    let mut limits = tiff::decoder::Limits::default();
    limits.decoding_buffer_size = MAX_GEOTIFF_BYTES;
    limits.intermediate_buffer_size = MAX_GEOTIFF_BYTES;
    decoder.with_limits(limits)
}

fn decode_via_tiff_crate(
    decoder: &mut Decoder<impl Read + Seek>,
    nodata: Option<f32>,
) -> Result<Vec<f32>, tiff::TiffError> {
    let image = decoder.read_image()?;
    let data: Vec<f32> = match image {
        DecodingResult::U8(v) => v
            .into_iter()
            .map(|x| apply_nodata(x as f32, nodata))
            .collect(),
        DecodingResult::U16(v) => v
            .into_iter()
            .map(|x| apply_nodata(x as f32, nodata))
            .collect(),
        DecodingResult::U32(v) => v
            .into_iter()
            .map(|x| apply_nodata(x as f32, nodata))
            .collect(),
        DecodingResult::U64(v) => v
            .into_iter()
            .map(|x| apply_nodata(x as f32, nodata))
            .collect(),
        DecodingResult::I8(v) => v
            .into_iter()
            .map(|x| sanitize_with_nodata_i64(x as i64, nodata))
            .collect(),
        DecodingResult::I16(v) => v
            .into_iter()
            .map(|x| sanitize_with_nodata_i64(x as i64, nodata))
            .collect(),
        DecodingResult::I32(v) => v
            .into_iter()
            .map(|x| sanitize_with_nodata_i64(x as i64, nodata))
            .collect(),
        DecodingResult::I64(v) => v
            .into_iter()
            .map(|x| sanitize_with_nodata_i64(x, nodata))
            .collect(),
        // Sanitized in place: this is the format the 1° bulk tiles arrive in,
        // and `collect`ing into a second buffer would double the ~467 MB peak.
        DecodingResult::F32(mut v) => {
            v.par_chunks_mut(64 * 1024).for_each(|chunk| {
                for z in chunk.iter_mut() {
                    *z = sanitize_with_nodata_f32(*z, nodata);
                }
            });
            v
        }
        DecodingResult::F16(v) => v
            .into_iter()
            .map(|x| sanitize_with_nodata_f32(x.to_f32(), nodata))
            .collect(),
        DecodingResult::F64(v) => v
            .into_iter()
            .map(|x| sanitize_with_nodata_f32(x as f32, nodata))
            .collect(),
    };
    Ok(data)
}

mod block_cache;
pub(super) use block_cache::ProfileBlock;
pub use block_cache::{BlockView, PreparedBlocks, TiledRaster};

fn load_geotiff_tile_with_limit(
    path: &Path,
    nominal_bounds: RasterBounds,
    label: &str,
    max_blob_bytes: usize,
) -> Option<TerrainTile> {
    // Every cached-tile decode passes through here, so this is where the disk
    // budget learns the tile is still in use. Freshly downloaded temporary
    // files are ignored by `touch`.
    crate::engine::disk_cache::touch(path);

    let max_blob_bytes = max_blob_bytes.min(MAX_GEOTIFF_BYTES);
    let mut file = match crate::offline_verification::open_source(path) {
        Ok(file) => file,
        Err(_) if !crate::engine::download_tracker::current_task_active() => return None,
        Err(e) => {
            eprintln!(
                "[{}] Could not read {:?}: {}",
                label,
                path.file_name().unwrap_or_default(),
                e
            );
            return None;
        }
    };
    let file_len = match file.metadata() {
        Ok(meta) => meta.len(),
        Err(e) => {
            eprintln!(
                "[{}] Could not stat {:?}: {}",
                label,
                path.file_name().unwrap_or_default(),
                e
            );
            return None;
        }
    };
    if file_len > max_blob_bytes as u64 {
        eprintln!(
            "[{}] Could not read {:?}: {}",
            label,
            path.file_name().unwrap_or_default(),
            blob::size_limit_error()
        );
        return None;
    }

    let mut magic = [0u8; 4];
    let magic_read = file.read_exact(&mut magic).is_ok();
    if let Err(e) = file.seek(SeekFrom::Start(0)) {
        eprintln!(
            "[{}] Could not seek {:?}: {}",
            label,
            path.file_name().unwrap_or_default(),
            e
        );
        return None;
    }
    let initial_cap = usize::try_from(file_len)
        .unwrap_or(max_blob_bytes)
        .min(max_blob_bytes);

    let (width, height, bounds, data) = if magic_read && blob::is_compressed(&magic) {
        let bytes = match blob::read_limited_with_hint(&mut file, max_blob_bytes, initial_cap)
            .and_then(|raw| blob::decompress_with_limit(raw, max_blob_bytes))
        {
            Ok(bytes) => bytes,
            Err(e) => {
                eprintln!(
                    "[{}] Could not read {:?}: {}",
                    label,
                    path.file_name().unwrap_or_default(),
                    e
                );
                return None;
            }
        };
        drop(file);
        if !has_tiff_magic(&bytes) {
            eprintln!(
                "[{}] {:?} is not a TIFF file",
                label,
                path.file_name().unwrap_or_default()
            );
            return None;
        }
        let decoder = match Decoder::new(Cursor::new(bytes.as_slice())) {
            Ok(d) => configure_decoder_limits(d),
            Err(e) => {
                eprintln!(
                    "[{}] TIFF header parse failed for {:?}: {}",
                    label,
                    path.file_name().unwrap_or_default(),
                    e
                );
                return None;
            }
        };
        let mut decoder = decoder;
        let (width, height) = match decoder.dimensions() {
            Ok(d) => d,
            Err(e) => {
                eprintln!(
                    "[{}] TIFF dimensions read failed for {:?}: {}",
                    label,
                    path.file_name().unwrap_or_default(),
                    e
                );
                return None;
            }
        };
        let bounds = georeferenced_bounds(&mut decoder, width, height, nominal_bounds, label)?;
        // A tile can contain valid terrain and NoData holes (notably the USGS
        // tiles extending into Canada). Respect the file's sentinel before any
        // interpolation or provider selection: -999999 is finite and otherwise
        // passes the generic sanity check, masking the global fallback source.
        let nodata = extract_nodata(&mut decoder);
        let data = if let Some(plan) =
            FastDecodePlan::from_decoder(&mut decoder, width, height, bytes.len() as u64)
        {
            drop(decoder);
            match plan.decode_from_bytes(&bytes, nodata) {
                Ok(data) => data,
                Err(_) if !crate::engine::download_tracker::current_task_active() => return None,
                Err(e) => {
                    eprintln!(
                        "[{}] TIFF decode failed for {:?}: {}",
                        label,
                        path.file_name().unwrap_or_default(),
                        e
                    );
                    return None;
                }
            }
        } else {
            match decode_via_tiff_crate(&mut decoder, nodata) {
                Ok(data) => data,
                Err(e) => {
                    eprintln!(
                        "[{}] TIFF decode failed for {:?}: {}",
                        label,
                        path.file_name().unwrap_or_default(),
                        e
                    );
                    return None;
                }
            }
        };
        (width, height, bounds, data)
    } else {
        if !magic_read || !has_tiff_magic(&magic) {
            eprintln!(
                "[{}] {:?} is not a TIFF file",
                label,
                path.file_name().unwrap_or_default()
            );
            return None;
        }
        let (width, height, bounds, nodata, fast_plan) = {
            let reader = BufReader::with_capacity(64 * 1024, &mut file);
            let mut decoder = match Decoder::new(reader) {
                Ok(d) => configure_decoder_limits(d),
                Err(e) => {
                    eprintln!(
                        "[{}] TIFF header parse failed for {:?}: {}",
                        label,
                        path.file_name().unwrap_or_default(),
                        e
                    );
                    return None;
                }
            };
            let (width, height) = match decoder.dimensions() {
                Ok(d) => d,
                Err(e) => {
                    eprintln!(
                        "[{}] TIFF dimensions read failed for {:?}: {}",
                        label,
                        path.file_name().unwrap_or_default(),
                        e
                    );
                    return None;
                }
            };
            let bounds = georeferenced_bounds(&mut decoder, width, height, nominal_bounds, label)?;
            let nodata = extract_nodata(&mut decoder);
            let fast_plan = FastDecodePlan::from_decoder(&mut decoder, width, height, file_len);
            (width, height, bounds, nodata, fast_plan)
        };

        let data = if let Some(plan) = fast_plan {
            if file
                .metadata()
                .map(|m| m.len() > max_blob_bytes as u64)
                .unwrap_or(true)
            {
                eprintln!(
                    "[{}] Could not read {:?}: {}",
                    label,
                    path.file_name().unwrap_or_default(),
                    blob::size_limit_error()
                );
                return None;
            }
            if plan.is_tiled && plan.chunks_across * plan.chunks_down > 1 {
                let lazy = std::sync::Arc::new(TiledRaster::new(file, nodata, plan));
                lazy.register_budget();
                if let Err(e) = lazy.validate_initial() {
                    eprintln!("[{label}] TIFF initial block decode failed: {e}");
                    return None;
                }
                return Some(TerrainTile {
                    bounds,
                    width: width as usize,
                    height: height as usize,
                    storage: super::TerrainStorage::Tiled(lazy),
                });
            }
            match plan.decode_from_file(&file, nodata) {
                Ok(data) => data,
                Err(_) if !crate::engine::download_tracker::current_task_active() => return None,
                Err(e) => {
                    eprintln!(
                        "[{}] TIFF decode failed for {:?}: {}",
                        label,
                        path.file_name().unwrap_or_default(),
                        e
                    );
                    return None;
                }
            }
        } else {
            if let Err(e) = file.seek(SeekFrom::Start(0)) {
                eprintln!(
                    "[{}] Could not seek {:?}: {}",
                    label,
                    path.file_name().unwrap_or_default(),
                    e
                );
                return None;
            }
            let bytes = match blob::read_limited_with_hint(&mut file, max_blob_bytes, initial_cap) {
                Ok(bytes) => bytes,
                Err(e) => {
                    eprintln!(
                        "[{}] Could not read {:?}: {}",
                        label,
                        path.file_name().unwrap_or_default(),
                        e
                    );
                    return None;
                }
            };
            drop(file);
            let mut decoder = match Decoder::new(Cursor::new(bytes)) {
                Ok(d) => configure_decoder_limits(d),
                Err(e) => {
                    eprintln!(
                        "[{}] TIFF header parse failed for {:?}: {}",
                        label,
                        path.file_name().unwrap_or_default(),
                        e
                    );
                    return None;
                }
            };
            match decode_via_tiff_crate(&mut decoder, nodata) {
                Ok(data) => data,
                Err(e) => {
                    eprintln!(
                        "[{}] TIFF decode failed for {:?}: {}",
                        label,
                        path.file_name().unwrap_or_default(),
                        e
                    );
                    return None;
                }
            }
        };
        (width, height, bounds, data)
    };

    let expected_len = width as usize * height as usize;
    if data.len() != expected_len {
        eprintln!(
            "[{}] load_geotiff_tile mismatch: data.len()={} vs expected={} ({}x{})",
            label,
            data.len(),
            expected_len,
            width,
            height
        );
        return None;
    }

    Some(TerrainTile {
        bounds,
        width: width as usize,
        height: height as usize,
        storage: super::TerrainStorage::Dense(data),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tiff::encoder::{TiffEncoder, colortype::Gray32Float};

    #[test]
    fn scene_pages_strip_rasters_and_selects_a_reduced_image_for_regional_meshes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scene.tif");
        let file = std::fs::File::create(&path).unwrap();
        let mut writer = TiffEncoder::new(file).unwrap();
        let mut base = writer.new_image::<Gray32Float>(64, 64).unwrap();
        base.rows_per_strip(8).unwrap();
        base.write_data(&[310.0; 64 * 64]).unwrap();
        let mut reduced = writer.new_image::<Gray32Float>(16, 16).unwrap();
        reduced
            .encoder()
            .write_tag(Tag::NewSubfileType, 1u32)
            .unwrap();
        reduced.rows_per_strip(4).unwrap();
        reduced.write_data(&[260.0; 16 * 16]).unwrap();
        drop(writer);
        let bounds = RasterBounds {
            west: -123.0,
            east: -122.0,
            south: 47.0,
            north: 48.0,
        };
        for (spacing, expected_size, expected_height) in [(5.0, 64, 310.0), (20_000.0, 16, 260.0)] {
            let tile = load_scene_tile(&path, bounds, spacing).unwrap();
            assert_eq!(tile.width, expected_size);
            let super::super::TerrainStorage::Tiled(raster) = &tile.storage else {
                panic!("expected a paged raster")
            };
            assert_eq!(raster.cached_block_count(), 0);
            assert_eq!(tile.sample(47.8, -122.8), Some(expected_height));
            assert_eq!(raster.cached_block_count(), 1);
        }
    }

    #[test]
    fn failed_lazy_block_read_is_retryable_after_file_repair() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retry.tif");
        let pixels: Vec<f32> = (0..70 * 50).map(|i| 100.0 + i as f32).collect();
        let raw = encode_predictor3_tiled_lzw_f32(70, 50, 32, 32, &pixels);
        std::fs::write(&path, &raw).unwrap();
        let tile = load_geotiff_tile(&path, BOUNDS, "retry-test").unwrap();
        let mut decoder = Decoder::new(Cursor::new(&raw)).unwrap();
        let offset = decoder.get_tag_u64_vec(Tag::TileOffsets).unwrap()[0] as usize;
        let count = decoder.get_tag_u64_vec(Tag::TileByteCounts).unwrap()[0] as usize;
        let mut damaged = raw.clone();
        damaged[offset..offset + count].fill(0);
        std::fs::write(&path, damaged).unwrap();
        let lat = BOUNDS.north - BOUNDS.height_degrees() / 100.0;
        let lon = BOUNDS.west + BOUNDS.width_degrees() / 140.0;
        assert!(tile.sample(lat, lon).is_none());
        std::fs::write(&path, &raw).unwrap();
        assert_eq!(tile.sample(lat, lon), Some(100.0));
    }

    fn cache_fixture(path: &Path) -> TerrainTile {
        let pixels: Vec<f32> = (0..70 * 50).map(|i| 100.0 + i as f32).collect();
        let raw = encode_predictor3_tiled_lzw_f32(70, 50, 32, 32, &pixels);
        std::fs::write(path, raw).unwrap();
        load_geotiff_tile(path, BOUNDS, "cache-test").unwrap()
    }

    #[test]
    fn prepared_blocks_are_pinned_and_unpinned_blocks_are_evicted() {
        let dir = tempfile::tempdir().unwrap();
        let tile = cache_fixture(&dir.path().join("pin.tif"));
        let super::super::TerrainStorage::Tiled(raster) = &tile.storage else {
            panic!("expected tiled storage")
        };
        let lease = raster.prepare_blocks(&[0], &|| true).unwrap();
        let count = raster.decode_count();
        assert_eq!(lease.block_count(), 1);
        assert!(lease.bytes() > 32 * 32 * 4);
        assert!(raster.trim_to_bytes(0) > 0);
        assert_eq!(raster.cached_block_count(), 1);
        assert_eq!(
            raster.sample_pixels(0, 0, 1, 1, 0.0, 0.0).unwrap(),
            Some(100.0)
        );
        assert_eq!(raster.decode_count(), count);
        drop(lease);
        assert_eq!(raster.trim_to_bytes(0), 1);
        assert_eq!(raster.cached_block_count(), 0);
        assert_eq!(
            raster.sample_pixels(0, 0, 1, 1, 0.0, 0.0).unwrap(),
            Some(100.0)
        );
        assert_eq!(raster.decode_count(), count + 1);
    }

    #[test]
    fn profile_reuses_one_block_and_preserves_interpolation_at_block_edges() {
        let dir = tempfile::tempdir().unwrap();
        let tile = cache_fixture(&dir.path().join("profile.tif"));
        let super::super::TerrainStorage::Tiled(raster) = &tile.storage else {
            panic!("expected tiled storage");
        };
        let mut profile = ProfileBlock::default();
        for x in [0, 1, 30, 31, 32, 33] {
            let scalar = raster.sample_pixels(x, 0, x + 1, 1, 0.25, 0.75).unwrap();
            let sampled = raster
                .sample_profile_pixels([x, x + 1], [0, 1], [0.25, 0.75], Some(&mut profile))
                .unwrap();
            assert_eq!(sampled.map(f64::to_bits), scalar.map(f64::to_bits));
        }
        let decodes = raster.decode_count();
        assert!(raster.trim_to_bytes(0) > 0);
        assert_eq!(raster.cached_block_count(), 1);
        assert_eq!(
            raster
                .sample_profile_pixels([32, 33], [0, 1], [0.0, 0.0], Some(&mut profile))
                .unwrap(),
            Some(132.0)
        );
        assert_eq!(raster.decode_count(), decodes);
        drop(profile);
        assert_eq!(raster.trim_to_bytes(0), 1);
    }

    #[test]
    fn profile_releases_previous_block_before_decoding_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let tile = cache_fixture(&dir.path().join("profile-budget.tif"));
        let super::super::TerrainStorage::Tiled(raster) = &tile.storage else {
            panic!("expected tiled storage");
        };
        let block_bytes = raster.prepare_blocks(&[0], &|| true).unwrap().bytes();
        raster.trim_to_bytes(0);
        raster.set_automatic_cache(false);
        raster.set_cache_limit(block_bytes);

        let mut profile = ProfileBlock::default();
        for x in [0, 32] {
            assert_eq!(
                raster
                    .sample_profile_pixels([x, x + 1], [0, 1], [0.0, 0.0], Some(&mut profile))
                    .unwrap(),
                Some(100.0 + x as f64)
            );
            assert_eq!(raster.cached_block_count(), 1);
        }
    }

    #[test]
    fn concurrent_block_requests_decode_once_and_completeness_retains_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let tile = cache_fixture(&dir.path().join("shared.tif"));
        let super::super::TerrainStorage::Tiled(raster) = &tile.storage else {
            panic!("expected tiled storage")
        };
        let before = raster.decode_count();
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                handles.push(scope.spawn(|| raster.prepare_blocks(&[0], &|| true).unwrap()));
            }
            for handle in handles {
                assert_eq!(handle.join().unwrap().block_count(), 1);
            }
        });
        assert_eq!(raster.decode_count(), before + 1);
        assert!(raster.region_complete(
            crate::engine::terrain::PixelWindow {
                x_start: 0,
                y_start: 0,
                x_end: 32,
                y_end: 32,
            },
            &|| true
        ));
        assert_eq!(raster.decode_count(), before + 1);
        assert_eq!(
            raster.sample_pixels(0, 0, 1, 1, 0.0, 0.0).unwrap(),
            Some(100.0)
        );
        assert_eq!(raster.decode_count(), before + 1);
    }

    #[test]
    fn block_completeness_preserves_partial_nodata_windows_and_edge_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("complete.tif");
        let mut pixels = vec![100.0; 70 * 50];
        pixels[31 * 70 + 31] = f32::NAN;
        pixels[49 * 70 + 69] = f32::NAN;
        std::fs::write(
            &path,
            encode_predictor3_tiled_lzw_f32(70, 50, 32, 32, &pixels),
        )
        .unwrap();
        let tile = load_geotiff_tile(&path, BOUNDS, "complete-test").unwrap();
        let super::super::TerrainStorage::Tiled(raster) = &tile.storage else {
            panic!("expected tiled storage")
        };
        assert_eq!(raster.block_is_all_finite(0, 0), None);
        let lease = raster.prepare_blocks(&[0, 1, 5], &|| true).unwrap();
        assert_eq!(raster.block_is_all_finite(0, 0), Some(false));
        assert_eq!(raster.block_is_all_finite(1, 0), Some(true));
        assert_eq!(raster.block_is_all_finite(2, 1), Some(false));
        assert_eq!(raster.block_is_all_finite(3, 0), None);
        let window = |x_start, y_start, x_end, y_end| crate::engine::terrain::PixelWindow {
            x_start,
            y_start,
            x_end,
            y_end,
        };
        assert!(!raster.region_complete(window(0, 0, 32, 32), &|| true));
        assert!(raster.region_complete(window(0, 0, 31, 31), &|| true));
        assert!(!raster.region_complete(window(64, 32, 70, 50), &|| true));
        assert!(raster.region_complete(window(64, 32, 69, 49), &|| true));
        assert!(!raster.region_complete(window(32, 0, 64, 32), &|| false));
        drop(lease);
        raster.trim_to_bytes(0);
        assert_eq!(raster.block_is_all_finite(0, 0), None);
    }

    #[test]
    fn lazy_raster_keeps_original_file_identity_across_atomic_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.tmp");
        let tile = cache_fixture(&path);
        let replacement = dir.path().join("replacement.tmp");
        let other = encode_predictor3_tiled_lzw_f32(70, 50, 32, 32, &vec![900.0; 70 * 50]);
        std::fs::write(&replacement, other).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        let lat = BOUNDS.north - BOUNDS.height_degrees() / 100.0;
        let lon = BOUNDS.west + BOUNDS.width_degrees() / 140.0;
        assert_eq!(tile.sample(lat, lon), Some(100.0));
        let new = load_geotiff_tile(&path, BOUNDS, "replacement-test").unwrap();
        assert_eq!(new.sample(lat, lon), Some(900.0));
    }

    #[test]
    fn eager_worker_does_not_preallocate_declared_padded_tile_size() {
        let state = TileDecompState::new(FastCompression::Lzw, MAX_GEOTIFF_BYTES).unwrap();
        assert_eq!(state.decomp_buf.capacity(), 0);
    }

    #[test]
    fn eager_file_rejects_oversized_compressed_input_before_reading_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut bytes = Cursor::new(Vec::new());
        TiffEncoder::new(&mut bytes)
            .unwrap()
            .write_image::<Gray32Float>(32, 32, &[100.0; 1024])
            .unwrap();
        let raw = bytes.into_inner();
        let mut decoder = Decoder::new(Cursor::new(&raw)).unwrap();
        let mut plan =
            FastDecodePlan::from_decoder(&mut decoder, 32, 32, raw.len() as u64).unwrap();
        plan.byte_counts[0] = 64 * 1024 * 1024 + 1;
        let reads = AtomicUsize::new(0);
        let result = plan.decode_from_reader(
            &|_, _| {
                reads.fetch_add(1, Ordering::Relaxed);
                Err(std::io::Error::other("unexpected eager input read"))
            },
            None,
        );
        assert!(result.is_err());
        assert_eq!(
            reads.load(Ordering::Relaxed),
            0,
            "oversized input must be rejected before any read or allocation"
        );
    }

    #[test]
    fn eager_file_input_waits_for_aggregate_scratch_before_reading() {
        use std::sync::mpsc;
        let mut bytes = Cursor::new(Vec::new());
        TiffEncoder::new(&mut bytes)
            .unwrap()
            .write_image::<Gray32Float>(32, 32, &[100.0; 1024])
            .unwrap();
        let raw = bytes.into_inner();
        let mut decoder = Decoder::new(Cursor::new(&raw)).unwrap();
        let plan = FastDecodePlan::from_decoder(&mut decoder, 32, 32, raw.len() as u64).unwrap();
        let permit = block_cache::ScratchPermit::acquire(
            block_cache::SCRATCH_LIMIT - 2 * 1024 * 1024,
            &|| true,
        )
        .unwrap();
        let (sender, receiver) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            plan.decode_from_reader(
                &|buffer, offset| {
                    sender.send(()).unwrap();
                    buffer.copy_from_slice(&raw[offset as usize..offset as usize + buffer.len()]);
                    Ok(())
                },
                None,
            )
        });
        let early = receiver.recv_timeout(std::time::Duration::from_millis(50));
        drop(permit);
        let pixels = worker.join().unwrap().unwrap();
        assert!(
            matches!(early, Err(mpsc::RecvTimeoutError::Timeout)),
            "input read escaped the shared scratch allowance"
        );
        assert_eq!(pixels, [100.0; 1024]);
    }

    #[test]
    fn tiny_malformed_tiff_cannot_request_gigabytes_of_block_scratch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge-padding.tif");
        let mut raw = encode_predictor3_tiled_lzw_f32(70, 50, 32, 32, &vec![100.0; 70 * 50]);
        let n = u16::from_le_bytes(raw[8..10].try_into().unwrap()) as usize;
        for i in 0..n {
            let at = 10 + 12 * i;
            let tag = u16::from_le_bytes(raw[at..at + 2].try_into().unwrap());
            if tag == 322 {
                raw[at + 2..at + 4].copy_from_slice(&4u16.to_le_bytes());
                raw[at + 8..at + 12].copy_from_slice(&16_777_216u32.to_le_bytes());
            }
            if tag == 324 || tag == 325 {
                raw[at + 4..at + 8].copy_from_slice(&2u32.to_le_bytes());
            }
        }
        std::fs::write(&path, &raw).unwrap();
        let mut decoder = Decoder::new(Cursor::new(&raw)).unwrap();
        let plan = FastDecodePlan::from_decoder(&mut decoder, 70, 50, raw.len() as u64).unwrap();
        assert_eq!(plan.max_chunk_decomp_bytes, MAX_GEOTIFF_BYTES);
        assert!(
            plan.decode_from_bytes(&raw, None).is_err(),
            "wrapped/eager decoding must enforce the same scratch bound"
        );
        let raster = std::sync::Arc::new(TiledRaster::new(
            std::fs::File::open(&path).unwrap(),
            None,
            plan,
        ));
        assert!(matches!(
            raster.prepare_blocks(&[0], &|| true),
            Err(super::super::TerrainReadError::LimitExceeded(_))
        ));
        assert_eq!(raster.cached_block_count(), 0);
    }

    #[test]
    fn block_eviction_shrinks_store_accounting_and_cancellation_does_not_poison_blocks() {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };
        let dir = tempfile::tempdir().unwrap();
        let tile = cache_fixture(&dir.path().join("accounting.tif"));
        let super::super::TerrainStorage::Tiled(raster) = &tile.storage else {
            panic!("expected tiled storage")
        };
        let initial = raster.memory_bytes();
        let entry = Arc::new(Mutex::new(initial));
        let total = Arc::new(AtomicUsize::new(initial));
        let budget = crate::engine::decoded_memory::test_budget(1024 * 1024);
        raster.attach_store_accounting(
            Arc::downgrade(&entry),
            Arc::downgrade(&total),
            Arc::downgrade(&budget),
            0,
            None,
        );
        assert!(matches!(
            raster.prepare_blocks(&[0], &|| false),
            Err(super::super::TerrainReadError::Canceled)
        ));
        let lease = raster.prepare_blocks(&[0], &|| true).unwrap();
        assert_eq!(lease.block_count(), 1);
        assert!(total.load(Ordering::Relaxed) > initial);
        drop(lease);
        raster.trim_to_bytes(0);
        assert_eq!(total.load(Ordering::Relaxed), raster.metadata_bytes());
        assert_eq!(*entry.lock().unwrap(), raster.metadata_bytes());
        let retry = raster.prepare_blocks(&[0], &|| true).unwrap();
        assert_eq!(retry.block_count(), 1);
    }

    #[test]
    fn cached_validity_avoids_extra_reads_and_new_blocks_notify_content_generation() {
        use std::sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        };
        let dir = tempfile::tempdir().unwrap();
        let tile = cache_fixture(&dir.path().join("generation.tif"));
        let super::super::TerrainStorage::Tiled(raster) = &tile.storage else {
            panic!("expected tiled storage")
        };
        let before = raster.decode_count();
        let generation = Arc::new(AtomicU64::new(0));
        raster.attach_content_generation(Arc::downgrade(&generation));
        assert!(raster.has_any_valid_data());
        assert_eq!(raster.decode_count(), before);
        assert_eq!(generation.load(Ordering::Relaxed), 0);
        let lease = raster.prepare_blocks(&[0], &|| true).unwrap();
        assert_eq!(generation.load(Ordering::Relaxed), 1);
        let duplicate = raster.prepare_blocks(&[0], &|| true).unwrap();
        assert_eq!(generation.load(Ordering::Relaxed), 1);
        drop((lease, duplicate));
        raster.trim_to_bytes(0);
        assert_eq!(generation.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn ui_warmup_deduplicates_jobs_before_worker_starts() {
        let dir = tempfile::tempdir().unwrap();
        let tile = cache_fixture(&dir.path().join("queue.tif"));
        let super::super::TerrainStorage::Tiled(raster) = &tile.storage else {
            panic!("expected tiled storage")
        };
        let before = raster.decode_count();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        pool.install(|| {
            for _ in 0..100 {
                raster.queue(0);
            }
            assert_eq!(raster.queued_count(), 1);
        });
        let _lease = raster.prepare_blocks(&[0], &|| true).unwrap();
        assert_eq!(raster.decode_count(), before + 1);
    }

    fn write_tile(path: &Path, data: &[f32; 4], nodata: Option<&str>) {
        let mut encoder = TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
        if let Some(nodata) = nodata {
            image.encoder().write_tag(Tag::GdalNodata, nodata).unwrap();
        }
        image.write_data(data).unwrap();
    }

    const BOUNDS: RasterBounds = RasterBounds {
        west: -79.0,
        south: 43.0,
        east: -78.0,
        north: 44.0,
    };

    #[test]
    fn cache_and_download_validation_bound_envelopes_before_tiff_decode() {
        let dir = tempfile::tempdir().unwrap();
        let mut encoded = Cursor::new(Vec::new());
        TiffEncoder::new(&mut encoded)
            .unwrap()
            .write_image::<Gray32Float>(32, 32, &[123.0; 1024])
            .unwrap();
        let original = encoded.into_inner();
        let packed = blob::compress(&original).unwrap();
        assert!(blob::is_compressed(&packed));
        // Providers validate download .tmp files through this same loader.
        // A small injected budget exercises expansion without GB fixtures.
        for name in ["cached.tif", "download.tmp"] {
            let path = dir.path().join(name);
            for stored in [&original, &packed] {
                std::fs::write(&path, stored).unwrap();
                assert!(
                    load_geotiff_tile_with_limit(&path, BOUNDS, "test", original.len() - 1)
                        .is_none()
                );
                let tile =
                    load_geotiff_tile_with_limit(&path, BOUNDS, "test", original.len()).unwrap();
                assert_eq!(tile.materialize_pixels(), [123.0; 1024]);
            }
        }
    }

    #[test]
    fn declared_nodata_is_unavailable_and_excluded_from_interpolation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usgs.tif");
        // The actual USGS Ontario tile uses -999999, which is finite and
        // escaped the generic elevation sanity check.
        write_tile(
            &path,
            &[120.0, -999_999.0, -999_999.0, -999_999.0],
            Some("-999999"),
        );
        let tile = load_geotiff_tile(&path, BOUNDS, "test").unwrap();
        assert_eq!(tile.sample(43.25, -78.25), None);
        assert_eq!(tile.sample(43.5, -78.5), Some(120.0));
        assert!(tile.has_any_valid_data());
    }

    #[test]
    fn entirely_nodata_tile_has_no_valid_elevations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.tif");
        write_tile(&path, &[-999_999.0; 4], Some("-999999"));
        let tile = load_geotiff_tile(&path, BOUNDS, "test").unwrap();
        assert!(!tile.has_any_valid_data());
    }

    #[test]
    fn blank_usgs_pixels_fall_through_to_glo30() {
        use super::super::{ElevationSource, TerrainManager, TerrainManagerConfig};
        let dir = tempfile::tempdir().unwrap();
        for subdir in ["3dep13", "glo30"] {
            std::fs::create_dir_all(dir.path().join(subdir)).unwrap();
        }
        write_tile(
            &dir.path().join("3dep13/USGS_13_n44w079.tif"),
            &[120.0, -999_999.0, -999_999.0, -999_999.0],
            Some("-999999"),
        );
        write_tile(
            &dir.path()
                .join("glo30/Copernicus_DSM_COG_10_N43_00_W079_00_DEM.tif"),
            &[135.0; 4],
            None,
        );
        let terrain = TerrainManager::with_config_prepared(
            Some(dir.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: true,
                enable_glo30: true,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        );
        let sample = terrain.get_elevation_sample_blocking(43.25, -78.25);
        assert_eq!(sample.source, ElevationSource::Glo30);
        assert_eq!(sample.elevation_m, 135.0);
        // Terrain display uses the cache-only path and must fill the same hole.
        assert_eq!(terrain.get_elevation_cached_only(43.25, -78.25), 135.0);
    }

    pub(crate) fn encode_predictor3_tiled_lzw_f32(
        width: u32,
        height: u32,
        tile_width: u32,
        tile_length: u32,
        pixels: &[f32],
    ) -> Vec<u8> {
        let tiles_across = width.div_ceil(tile_width) as usize;
        let tiles_down = height.div_ceil(tile_length) as usize;
        let num_tiles = tiles_across * tiles_down;
        let tw = tile_width as usize;
        let tl = tile_length as usize;
        let row_bytes = tw * 4;

        let mut compressed_tiles = Vec::with_capacity(num_tiles);
        for ty in 0..tiles_down {
            for tx in 0..tiles_across {
                let mut raw_tile = vec![0u8; tl * row_bytes];
                for r in 0..tl {
                    let img_y = ty * tl + r;
                    let row_out = &mut raw_tile[r * row_bytes..(r + 1) * row_bytes];
                    // Shuffle big-endian float bytes into 4 planes across `tw`.
                    for c in 0..tw {
                        let img_x = tx * tw + c;
                        let val = if img_y < height as usize && img_x < width as usize {
                            pixels[img_y * width as usize + img_x]
                        } else {
                            0.0
                        };
                        let be = val.to_bits().to_be_bytes();
                        row_out[c] = be[0];
                        row_out[tw + c] = be[1];
                        row_out[tw * 2 + c] = be[2];
                        row_out[tw * 3 + c] = be[3];
                    }
                    // Horizontal byte differencing across the row.
                    for i in (1..row_bytes).rev() {
                        row_out[i] = row_out[i].wrapping_sub(row_out[i - 1]);
                    }
                }
                let mut lzw_enc =
                    weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8);
                compressed_tiles.push(lzw_enc.encode(&raw_tile).unwrap());
            }
        }

        // Build a minimal little-endian tiled TIFF with Predictor=3, Compression=5 (LZW), SampleFormat=3 (IEEEFP).
        let mut buf = Vec::new();
        buf.extend_from_slice(b"II\x2a\x00");
        buf.extend_from_slice(&8u32.to_le_bytes()); // IFD at offset 8

        let num_entries: u16 = 12;
        let ifd_size = 2 + (num_entries as usize) * 12 + 4;
        let offsets_pos = 8 + ifd_size;
        let counts_pos = offsets_pos + num_tiles * 4;
        let nodata_str = b"-999999\0";
        let nodata_pos = counts_pos + num_tiles * 4;
        let data_pos = nodata_pos + nodata_str.len();

        let mut tile_offsets = Vec::with_capacity(num_tiles);
        let mut tile_counts = Vec::with_capacity(num_tiles);
        let mut cur = data_pos as u32;
        for tile in &compressed_tiles {
            tile_offsets.push(cur);
            tile_counts.push(tile.len() as u32);
            cur += tile.len() as u32;
        }

        buf.extend_from_slice(&num_entries.to_le_bytes());
        let mut write_entry = |tag: u16, ty: u16, count: u32, val: u32| {
            buf.extend_from_slice(&tag.to_le_bytes());
            buf.extend_from_slice(&ty.to_le_bytes());
            buf.extend_from_slice(&count.to_le_bytes());
            buf.extend_from_slice(&val.to_le_bytes());
        };
        write_entry(256, 4, 1, width); // ImageWidth
        write_entry(257, 4, 1, height); // ImageLength
        write_entry(258, 3, 1, 32); // BitsPerSample
        write_entry(259, 3, 1, 5); // Compression = LZW
        write_entry(262, 3, 1, 1); // Photometric = BlackIsZero
        write_entry(277, 3, 1, 1); // SamplesPerPixel = 1
        write_entry(284, 3, 1, 1); // PlanarConfig = Chunky
        write_entry(317, 3, 1, 3); // Predictor = FloatingPoint
        write_entry(322, 3, 1, tile_width); // TileWidth
        write_entry(323, 3, 1, tile_length); // TileLength
        if num_tiles == 1 {
            write_entry(324, 4, 1, tile_offsets[0]);
            write_entry(325, 4, 1, tile_counts[0]);
        } else {
            write_entry(324, 4, num_tiles as u32, offsets_pos as u32); // TileOffsets
            write_entry(325, 4, num_tiles as u32, counts_pos as u32); // TileByteCounts
        }
        // Replace entry count to include SampleFormat and GdalNodata:
        let entries_len_pos = 8;
        let total_entries: u16 = 14;
        let ifd_size = 2 + (total_entries as usize) * 12 + 4;
        let offsets_pos = 8 + ifd_size;
        let counts_pos = offsets_pos + num_tiles * 4;
        let nodata_pos = counts_pos + num_tiles * 4;
        let data_pos = nodata_pos + nodata_str.len();
        buf.truncate(entries_len_pos);
        buf.extend_from_slice(&total_entries.to_le_bytes());

        let mut tile_offsets = Vec::with_capacity(num_tiles);
        let mut tile_counts = Vec::with_capacity(num_tiles);
        let mut cur = data_pos as u32;
        for tile in &compressed_tiles {
            tile_offsets.push(cur);
            tile_counts.push(tile.len() as u32);
            cur += tile.len() as u32;
        }
        let mut write_entry = |tag: u16, ty: u16, count: u32, val: u32| {
            buf.extend_from_slice(&tag.to_le_bytes());
            buf.extend_from_slice(&ty.to_le_bytes());
            buf.extend_from_slice(&count.to_le_bytes());
            buf.extend_from_slice(&val.to_le_bytes());
        };
        write_entry(256, 4, 1, width);
        write_entry(257, 4, 1, height);
        write_entry(258, 3, 1, 32);
        write_entry(259, 3, 1, 5);
        write_entry(262, 3, 1, 1);
        write_entry(277, 3, 1, 1);
        write_entry(284, 3, 1, 1);
        write_entry(317, 3, 1, 3);
        write_entry(322, 3, 1, tile_width);
        write_entry(323, 3, 1, tile_length);
        write_entry(324, 4, num_tiles as u32, offsets_pos as u32);
        write_entry(325, 4, num_tiles as u32, counts_pos as u32);
        write_entry(339, 3, 1, 3); // SampleFormat = IEEEFP
        write_entry(42113, 2, nodata_str.len() as u32, nodata_pos as u32); // GdalNodata
        buf.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0

        for &off in &tile_offsets {
            buf.extend_from_slice(&off.to_le_bytes());
        }
        for &cnt in &tile_counts {
            buf.extend_from_slice(&cnt.to_le_bytes());
        }
        buf.extend_from_slice(nodata_str);
        for tile in &compressed_tiles {
            buf.extend_from_slice(tile);
        }
        buf
    }

    #[test]
    fn fast_decoder_matches_tiff_crate_across_codecs_predictors_and_edge_tiles() {
        use tiff::encoder::{Compression, colortype::GrayI16};

        let dir = tempfile::tempdir().unwrap();

        // 1. Padded tiled LZW + Predictor 3 (exact format of USGS 3DEP 1/3-arcsec bulk COGs),
        // with non-multiple dimensions (70x50 over 32x32 tiles), NoData, NaN, and out-of-range values.
        let width = 70u32;
        let height = 50u32;
        let mut pixels = Vec::with_capacity((width * height) as usize);
        for i in 0..(width * height) {
            let v = match i % 29 {
                0 => -999_999.0,
                1 => f32::NAN,
                2 => -2_000_000.0,
                _ => 250.25 + (i as f32 * 0.13).sin() * 1200.0,
            };
            pixels.push(v);
        }
        let tiled_bytes = encode_predictor3_tiled_lzw_f32(width, height, 32, 32, &pixels);
        let mut ref_decoder =
            configure_decoder_limits(Decoder::new(Cursor::new(tiled_bytes.as_slice())).unwrap());
        let ref_nodata = extract_nodata(&mut ref_decoder);
        assert_eq!(ref_nodata, Some(-999_999.0));
        assert!(
            FastDecodePlan::from_decoder(&mut ref_decoder, width, height, tiled_bytes.len() as u64)
                .is_some()
        );
        let expected = decode_via_tiff_crate(&mut ref_decoder, ref_nodata).unwrap();

        for (name, payload) in [
            ("tiled_raw.tif", tiled_bytes.clone()),
            ("tiled_wrapped.tif", blob::compress(&tiled_bytes).unwrap()),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, &payload).unwrap();
            let decoded = load_geotiff_tile(&path, BOUNDS, "test").unwrap();
            assert_eq!(decoded.width, width as usize);
            assert_eq!(decoded.height, height as usize);
            if name == "tiled_raw.tif" {
                assert!(
                    matches!(decoded.storage, super::super::TerrainStorage::Tiled(_)),
                    "unwrapped multi-tile GeoTIFF should load lazily"
                );
            }
            let actual = decoded.materialize_pixels();
            for (idx, (&a, &b)) in actual.iter().zip(expected.iter()).enumerate() {
                assert!(
                    (a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits(),
                    "{name} pixel {idx} mismatch: {a} vs {b}"
                );
            }
        }

        // 2. Striped Deflate, LZW, and Uncompressed f32 & i16 rasters.
        for compression in [
            Compression::Uncompressed,
            Compression::Lzw,
            Compression::Deflate(Default::default()),
        ] {
            let mut f32_buf = Cursor::new(Vec::new());
            TiffEncoder::new(&mut f32_buf)
                .unwrap()
                .with_compression(compression)
                .write_image::<Gray32Float>(width, height, &pixels)
                .unwrap();
            let raw_f32 = f32_buf.into_inner();
            let path_f32 = dir.path().join("strip_f32.tif");
            std::fs::write(&path_f32, &raw_f32).unwrap();
            let mut dec =
                configure_decoder_limits(Decoder::new(Cursor::new(raw_f32.as_slice())).unwrap());
            assert!(
                FastDecodePlan::from_decoder(&mut dec, width, height, raw_f32.len() as u64)
                    .is_some()
            );
            let exp_f32 = decode_via_tiff_crate(&mut dec, None).unwrap();
            let got_f32 = load_geotiff_tile(&path_f32, BOUNDS, "test")
                .unwrap()
                .materialize_pixels();
            for (&a, &b) in got_f32.iter().zip(exp_f32.iter()) {
                assert!((a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits());
            }

            let i16_pixels: Vec<i16> = (0..(width * height) as i32)
                .map(|i| {
                    if i % 19 == 0 {
                        -32768
                    } else {
                        (i % 4000 - 200) as i16
                    }
                })
                .collect();
            let mut i16_buf = Cursor::new(Vec::new());
            TiffEncoder::new(&mut i16_buf)
                .unwrap()
                .with_compression(compression)
                .write_image::<GrayI16>(width, height, &i16_pixels)
                .unwrap();
            let raw_i16 = i16_buf.into_inner();
            let path_i16 = dir.path().join("strip_i16.tif");
            std::fs::write(&path_i16, &raw_i16).unwrap();
            let mut dec =
                configure_decoder_limits(Decoder::new(Cursor::new(raw_i16.as_slice())).unwrap());
            assert!(
                FastDecodePlan::from_decoder(&mut dec, width, height, raw_i16.len() as u64)
                    .is_some()
            );
            let exp_i16 = decode_via_tiff_crate(&mut dec, None).unwrap();
            let got_i16 = load_geotiff_tile(&path_i16, BOUNDS, "test")
                .unwrap()
                .materialize_pixels();
            for (&a, &b) in got_i16.iter().zip(exp_i16.iter()) {
                assert!((a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits());
            }
        }
    }

    #[test]
    #[ignore]
    fn benchmark_real_cached_usgs_13_tile() {
        let path = Path::new(
            r"D:\code\ridgecast\output\site-finder-water-visual\run\cache\terrain\3dep13\USGS_13_n48w123.tif",
        );
        if !path.exists() {
            eprintln!("cached tile not found at {:?}", path);
            return;
        }
        let bounds = RasterBounds {
            west: -123.0,
            south: 47.0,
            east: -122.0,
            north: 48.0,
        };

        // Measure reference tiff crate path (whole-file read + Decoder::read_image).
        let t_ref_start = std::time::Instant::now();
        let raw_bytes = blob::read_with_limit(path, MAX_GEOTIFF_BYTES).unwrap();
        let mut ref_decoder =
            configure_decoder_limits(Decoder::new(Cursor::new(raw_bytes.as_slice())).unwrap());
        let nodata = extract_nodata(&mut ref_decoder);
        let ref_data = decode_via_tiff_crate(&mut ref_decoder, nodata).unwrap();
        let ref_elapsed = t_ref_start.elapsed();
        drop(ref_decoder);
        drop(raw_bytes);

        // 1. Measure lazy load + on-demand sub-tile sampling for a 500-point link profile.
        let t_lazy_open = std::time::Instant::now();
        let lazy_tile = load_geotiff_tile(path, bounds, "bench").unwrap();
        let lazy_open_dt = t_lazy_open.elapsed();
        let initial_mem = lazy_tile.mem_bytes();

        let t_profile = std::time::Instant::now();
        let mut profile_sum = 0.0f64;
        for i in 0..500 {
            let t = i as f64 / 499.0;
            let lat = 47.20 + t * 0.45;
            let lon = -122.75 + t * 0.50;
            if let Some(z) = lazy_tile.sample(lat, lon) {
                profile_sum += z;
            }
        }
        let profile_dt = t_profile.elapsed();
        let profile_mem = lazy_tile.mem_bytes();
        println!(
            "  lazy open: {:.2} ms (mem={:.2} MiB), 500-pt profile sample: {:.2} ms (mem={:.2} MiB vs {:.2} MiB full, sum={:.1})",
            lazy_open_dt.as_secs_f64() * 1000.0,
            initial_mem as f64 / (1024.0 * 1024.0),
            profile_dt.as_secs_f64() * 1000.0,
            profile_mem as f64 / (1024.0 * 1024.0),
            ref_data.len() as f64 * 4.0 / (1024.0 * 1024.0),
            profile_sum
        );

        // 2. Warm up + measure full-tile materialize over 3 runs.
        let mut best_fast = std::time::Duration::MAX;
        let mut materialized = Vec::new();
        for run in 0..3 {
            let t0 = std::time::Instant::now();
            let decoded = load_geotiff_tile(path, bounds, "bench").unwrap();
            let pixels = decoded.materialize_pixels();
            let dt = t0.elapsed();
            println!(
                "  full materialize run {}: {:.3}s (resident={:.2} MB)",
                run + 1,
                dt.as_secs_f64(),
                decoded.mem_bytes() as f64 / (1024.0 * 1024.0)
            );
            best_fast = best_fast.min(dt);
            materialized = pixels;
        }
        println!(
            "USGS_13_n48w123.tif ({}x{}): reference={:.3}s, full_materialize_best={:.3}s (reference/materialize time ratio={:.2}; full materialization is a sequential diagnostic)",
            lazy_tile.width,
            lazy_tile.height,
            ref_elapsed.as_secs_f64(),
            best_fast.as_secs_f64(),
            ref_elapsed.as_secs_f64() / best_fast.as_secs_f64()
        );

        assert_eq!(materialized.len(), ref_data.len());
        materialized
            .par_chunks(65_536)
            .zip(ref_data.par_chunks(65_536))
            .for_each(|(a_chunk, b_chunk)| {
                for (&a, &b) in a_chunk.iter().zip(b_chunk.iter()) {
                    assert!(
                        (a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits(),
                        "mismatch: fast={a} vs ref={b}"
                    );
                }
            });
    }
}
