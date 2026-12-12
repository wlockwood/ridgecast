//! Validate every native-reader allocation claim before handing it to `las`.
//!
//! This is a metadata pass, not a second point decode. Local files remain
//! streamed, with no point-count limit. The fixed metadata/codec allowances in
//! `memory` cover serial readers; parallel codec waves add explicit admitted
//! bounds for every extra model, table, compressed and decompressed buffer.
use super::*;
use std::io::{Read, Seek, SeekFrom};

/// Compact projection input: optional LAS fields and per-point extra bytes are
/// discarded before the reusable projection batch is retained.
pub(super) struct InputPoint {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub class: u8,
    pub usable: bool,
}
impl From<las::Point> for InputPoint {
    fn from(point: las::Point) -> Self {
        Self {
            x: point.x,
            y: point.y,
            z: point.z,
            class: u8::from(point.classification),
            usable: !point.is_withheld,
        }
    }
}

pub(super) fn serial_projection_bytes() -> u64 {
    memory::CHUNK_POINTS as u64 * std::mem::size_of::<InputPoint>() as u64
}

/// The codec choice and its admitted batch stay together. In particular,
/// enabling las's optional feature must never silently select its new default.
pub(super) struct NativeReader {
    reader: Reader,
    batch_points: usize,
    parallel: bool,
    admitted_bytes: u64,
    raw_points: Vec<las::Point>,
}
impl std::ops::Deref for NativeReader {
    type Target = Reader;
    fn deref(&self) -> &Reader {
        &self.reader
    }
}
impl std::ops::DerefMut for NativeReader {
    fn deref_mut(&mut self) -> &mut Reader {
        &mut self.reader
    }
}

pub(super) trait PointStream {
    fn header(&self) -> &las::Header;
    fn batch_points(&self) -> usize;
    fn decode_bytes(&self) -> u64;
    fn read_batch(
        &mut self,
        points: &mut Vec<InputPoint>,
        cancel: &AtomicBool,
    ) -> SurfaceResult<()>;
}
fn active(cancel: &AtomicBool) -> SurfaceResult<()> {
    if cancel.load(Ordering::Relaxed) || !crate::engine::download_tracker::current_task_active() {
        Err(SurfaceError::canceled())
    } else {
        Ok(())
    }
}
impl PointStream for Reader {
    fn header(&self) -> &las::Header {
        self.header()
    }
    fn batch_points(&self) -> usize {
        memory::CHUNK_POINTS
    }
    fn decode_bytes(&self) -> u64 {
        memory::native_decode_bytes()
    }
    fn read_batch(
        &mut self,
        points: &mut Vec<InputPoint>,
        cancel: &AtomicBool,
    ) -> SurfaceResult<()> {
        points.clear();
        for index in 0..memory::CHUNK_POINTS {
            if index.is_multiple_of(1024) {
                active(cancel)?;
            }
            let Some(point) = self.read_point().map_err(malformed)? else {
                break;
            };
            points.push(point.into());
        }
        active(cancel)
    }
}
impl PointStream for NativeReader {
    fn header(&self) -> &las::Header {
        self.reader.header()
    }
    fn batch_points(&self) -> usize {
        self.batch_points
    }
    fn decode_bytes(&self) -> u64 {
        self.admitted_bytes
    }
    fn read_batch(
        &mut self,
        points: &mut Vec<InputPoint>,
        cancel: &AtomicBool,
    ) -> SurfaceResult<()> {
        if !self.parallel {
            return PointStream::read_batch(&mut self.reader, points, cancel);
        }
        active(cancel)?;
        // las's bulk call is required: read_point only decompresses one LAZ
        // chunk, even when the optional parallel codec was selected. Both this
        // temporary LAS-point array and the codec's raw array were admitted.
        self.raw_points.clear();
        self.raw_points
            .try_reserve_exact(self.batch_points)
            .map_err(|e| {
                memory::too_large(format!("could not allocate native codec batch: {e}"))
            })?;
        let result = self
            .reader
            .read_points_into(self.batch_points as u64, &mut self.raw_points);
        active(cancel)?;
        result.map_err(malformed)?;
        points.clear();
        for (index, point) in self.raw_points.drain(..).enumerate() {
            if index.is_multiple_of(1024) {
                active(cancel)?;
            }
            points.push(point.into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct ParallelLayout {
    record_size: u64,
    max_chunk_points: u64,
    min_chunk_points: u64,
    max_chunk_bytes: u64,
    encoded_bytes: u64,
    chunks: usize,
}
impl ParallelLayout {
    /// Bound the actual laz 0.12 parallel implementation: compressed wave
    /// buffer, retained decompressed tail, raw LAS buffer, attributed points,
    /// compact projection input and one codec/model allowance per worker.
    /// Factors of four cover growth and old/new allocations during resizing.
    fn peak(self, batch_points: usize, workers: usize) -> SurfaceResult<u64> {
        let batch_points = batch_points as u64;
        let per_point = memory::add(
            std::mem::size_of::<InputPoint>() as u64 + std::mem::size_of::<las::Point>() as u64,
            self.record_size.saturating_mul(8),
        )?;
        // decompress_many reads only enough whole chunks to satisfy this
        // batch, rather than retaining the entire compressed source file.
        let window_chunks = usize::try_from(batch_points.div_ceil(self.min_chunk_points.max(1)))
            .unwrap_or(usize::MAX)
            .min(self.chunks);
        let encoded_window = self
            .encoded_bytes
            .min((window_chunks as u64).saturating_mul(self.max_chunk_bytes));
        let scratch = memory::add(
            encoded_window.saturating_mul(4),
            self.max_chunk_points
                .saturating_mul(self.record_size)
                .saturating_mul(4),
        )?;
        let models = memory::mul(workers, memory::NATIVE_CODEC_BYTES as usize)?;
        // laz collects the irregular input/output chunk pairs into a Vec.
        // The iterator has no size hint, so include capacity growth and the
        // old allocation during reallocation, separately from the chunk table.
        let jobs = memory::mul(window_chunks, 4 * std::mem::size_of::<(&[u8], &mut [u8])>())?;
        memory::add(
            memory::add(
                memory::NATIVE_METADATA_BYTES + memory::ENCODED_IO_BYTES,
                memory::CHUNK_POINTS as u64 * std::mem::size_of::<DecodedPoint>() as u64,
            )?,
            memory::add(
                models,
                memory::add(
                    jobs,
                    memory::add(scratch, batch_points.saturating_mul(per_point))?,
                )?,
            )?,
        )
    }

    fn admitted_batch(self, workers: usize, allowance: u64) -> Option<usize> {
        let workers = workers.min(self.chunks);
        if workers < 2 || self.max_chunk_points == 0 {
            return None;
        }
        // All configured workers can run tiny chunks in a variable-size table,
        // even when a smaller output batch was requested: charge all of them.
        for width in (2..=workers).rev() {
            let count = self.max_chunk_points.checked_mul(width as u64)?;
            let count = usize::try_from(count).ok()?;
            if self.peak(count, workers).ok()? <= allowance {
                return Some(count);
            }
        }
        None
    }
}

/// Validation and las/laz must see the same bytes, including later layer-size
/// headers. A same-handle original file is insufficient against in-place writes.
/// tempfile() denies sharing on Windows and is anonymous/unlinked on Unix.
/// Copy the initially observed extent with fixed scratch, then never write this
/// private handle again. Concurrent edits during copying can produce malformed
/// input, which is still validated against exactly the bytes decoded afterward.
pub(super) fn snapshot(path: &Path, cancel: &AtomicBool) -> SurfaceResult<std::fs::File> {
    use std::io::Write;
    memory::admit_bytes(memory::ENCODED_IO_BYTES)?;
    let check = || {
        if cancel.load(Ordering::Relaxed) || !crate::engine::download_tracker::current_task_active()
        {
            Err(SurfaceError::canceled())
        } else {
            Ok(())
        }
    };
    check()?;
    let io_error = |error| {
        SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("could not snapshot local LiDAR {}: {error}", path.display()),
        )
    };
    let mut source = std::fs::File::open(path).map_err(io_error)?;
    let mut remaining = source.metadata().map_err(io_error)?.len();
    let mut snapshot = tempfile::tempfile().map_err(io_error)?;
    let mut chunk = [0u8; memory::ENCODED_IO_BYTES as usize];
    while remaining != 0 {
        check()?;
        let length = remaining.min(chunk.len() as u64) as usize;
        source.read_exact(&mut chunk[..length]).map_err(io_error)?;
        snapshot.write_all(&chunk[..length]).map_err(io_error)?;
        remaining -= length as u64;
    }
    check()?;
    snapshot.seek(SeekFrom::Start(0)).map_err(io_error)?;
    Ok(snapshot)
}

#[cfg(test)]
thread_local! {
    pub(super) static AFTER_VALIDATION: std::cell::RefCell<Option<Box<dyn FnOnce() + Send>>> = const { std::cell::RefCell::new(None) };
}

fn malformed(detail: impl std::fmt::Display) -> SurfaceError {
    SurfaceError::new(
        SurfaceErrorCode::PdalFailed,
        format!("invalid native LiDAR: {detail}"),
    )
}
fn io_failure(error: std::io::Error) -> SurfaceError {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<SurfaceError>())
        .cloned()
        .unwrap_or_else(|| malformed(error))
}
fn at<R: Read + Seek, const N: usize>(input: &mut R, offset: u64) -> SurfaceResult<[u8; N]> {
    input.seek(SeekFrom::Start(offset)).map_err(io_failure)?;
    let mut bytes = [0; N];
    input.read_exact(&mut bytes).map_err(io_failure)?;
    Ok(bytes)
}
fn u16_at(bytes: &[u8], n: usize) -> u16 {
    u16::from_le_bytes([bytes[n], bytes[n + 1]])
}
fn u32_at(bytes: &[u8], n: usize) -> u32 {
    u32::from_le_bytes(bytes[n..n + 4].try_into().expect("fixed metadata field"))
}
fn u64_at(bytes: &[u8], n: usize) -> u64 {
    u64::from_le_bytes(bytes[n..n + 8].try_into().expect("fixed metadata field"))
}
/// Rejects a claimed allocation of `bytes` that exceeds `limit`; `kind` names it in the error.
fn bounded(bytes: u64, limit: u64, kind: &str) -> SurfaceResult<()> {
    if bytes > limit {
        return Err(memory::too_large(format!(
            "native LiDAR {kind} needs {bytes} bytes, exceeding the bounded {limit}-byte allowance"
        )));
    }
    Ok(())
}
/// Returns `offset + size`, erroring if it overflows or lies past `length` (the containing
/// region's end).
fn endpoint(offset: u64, size: u64, length: u64) -> SurfaceResult<u64> {
    let end = memory::add(offset, size)?;
    if end > length {
        return Err(malformed(
            "metadata or point records extend beyond the file",
        ));
    }
    Ok(end)
}

#[cfg(test)]
pub(super) fn reader<R: Read + Seek + Send + Sync + 'static>(
    input: R,
) -> SurfaceResult<NativeReader> {
    reader_cancellable(input, &AtomicBool::new(false))
}

/// Validates `input`'s declared allocations, then builds the `las` reader positioned at the
/// start. Cancellation is checked on every read and seek during validation, so a hostile or
/// huge file cannot stall cancel. Callers pass a private `snapshot` so validation and decode
/// see identical bytes.
pub(super) fn reader_cancellable<R: Read + Seek + Send + Sync + 'static>(
    mut input: R,
    cancel: &AtomicBool,
) -> SurfaceResult<NativeReader> {
    let _read = compiler::span(compiler::BuildStage::Read, 0, 0);
    // The caller has subtracted live raster/journal/encoded allocations. This
    // phase reserves bounded codec + metadata + reusable point chunk, rather
    // than assuming every candidate occupies the maximum response size.
    memory::admit_bytes(memory::native_decode_bytes())?;
    struct Checked<'a, R> {
        input: &'a mut R,
        cancel: &'a AtomicBool,
    }
    impl<R> Checked<'_, R> {
        fn check(&self) -> std::io::Result<()> {
            if self.cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::current_task_active()
            {
                Err(std::io::Error::other("LiDAR preparation canceled"))
            } else {
                Ok(())
            }
        }
    }
    impl<R: Read> Read for Checked<'_, R> {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            self.check()?;
            self.input.read(bytes)
        }
    }
    impl<R: Seek> Seek for Checked<'_, R> {
        fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
            self.check()?;
            self.input.seek(position)
        }
    }
    let result = validate(&mut Checked {
        input: &mut input,
        cancel,
    });
    if cancel.load(Ordering::Relaxed) || !crate::engine::download_tracker::current_task_active() {
        return Err(SurfaceError::canceled());
    }
    let layout = result?;
    #[cfg(test)]
    AFTER_VALIDATION.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });
    input.seek(SeekFrom::Start(0)).map_err(malformed)?;
    let batch = layout
        .filter(|_| runtime::in_cpu_pool())
        .and_then(|layout| {
            layout.admitted_batch(runtime::current_config().workers, memory::available())
        });
    let parallel = batch.is_some();
    let options = las::ReaderOptions::default().with_laz_parallelism(if parallel {
        las::LazParallelism::Yes
    } else {
        las::LazParallelism::No
    });
    Ok(NativeReader {
        reader: Reader::with_options(input, options).map_err(malformed)?,
        batch_points: batch.unwrap_or(memory::CHUNK_POINTS),
        parallel,
        admitted_bytes: match (layout, batch) {
            (Some(layout), Some(batch)) => {
                layout.peak(batch, runtime::current_config().workers.min(layout.chunks))?
            }
            _ => memory::native_decode_bytes(),
        },
        raw_points: Vec::new(),
    })
}

/// Walks the LAS/LAZ header, VLRs, and EVLRs without decoding points, charging each one's
/// worst-case native allocation against `NATIVE_METADATA_BYTES`. The `* 2` factors and `512`
/// per-record constants are deliberately conservative upper bounds for las's internal copies
/// and per-record overhead. Compressed files also get `validate_zip`.
fn validate<R: Read + Seek>(input: &mut R) -> SurfaceResult<Option<ParallelLayout>> {
    let length = input.seek(SeekFrom::End(0)).map_err(malformed)?;
    input.seek(SeekFrom::Start(0)).map_err(malformed)?;
    // raw::Header's only dynamic field is header_size:u16 padding (<=64 KiB).
    let header = las::raw::Header::read_from(&mut *input).map_err(malformed)?;
    let point_offset = u64::from(header.offset_to_point_data);
    let mut metadata = memory::add(
        point_offset.saturating_mul(2),
        u64::from(header.number_of_variable_length_records) * 512,
    )?;
    bounded(
        metadata,
        memory::NATIVE_METADATA_BYTES,
        "header/VLR storage",
    )?;
    endpoint(0, point_offset, length)?;
    let mut offset = u64::from(header.header_size);
    let mut zip = None;
    for _ in 0..header.number_of_variable_length_records {
        endpoint(offset, 54, point_offset)?;
        let raw = at::<_, 54>(input, offset)?;
        let size = u64::from(u16_at(&raw, 20));
        offset = endpoint(offset, 54, point_offset)?;
        let end = endpoint(offset, size, point_offset)?;
        // LASzip VLR: user id "laszip encoded", record id 22204.
        if raw[2..18].starts_with(b"laszip encoded") && u16_at(&raw, 18) == 22204 {
            if zip.is_some() {
                return Err(malformed("duplicate LASzip metadata"));
            }
            let mut bytes = try_filled_vec(size as usize, 0u8)?;
            input.read_exact(&mut bytes).map_err(malformed)?;
            zip = Some(bytes);
        }
        offset = end;
    }
    let points = if header.number_of_point_records != 0 {
        u64::from(header.number_of_point_records)
    } else {
        header
            .large_file
            .map_or(0, |large| large.number_of_point_records)
    };
    let record_size = u64::from(header.point_data_record_length);
    let point_bytes = points
        .checked_mul(record_size)
        .ok_or_else(|| memory::too_large("native point extent overflowed"))?;
    let uncompressed_end = memory::add(point_offset, point_bytes)?;
    let compressed = header.point_data_record_format & 0x80 != 0;
    if !compressed {
        endpoint(point_offset, point_bytes, length)?;
    }
    if let Some(evlr) = header.evlr.filter(|e| e.number_of_evlrs != 0) {
        // las reads the gap before EVLRs into header padding for LAS files.
        let gap = if compressed {
            0
        } else {
            evlr.start_of_first_evlr.saturating_sub(uncompressed_end)
        };
        metadata = memory::add(
            metadata,
            memory::add(gap.saturating_mul(2), u64::from(evlr.number_of_evlrs) * 512)?,
        )?;
        bounded(
            metadata,
            memory::NATIVE_METADATA_BYTES,
            "EVLR headers/padding",
        )?;
        offset = evlr.start_of_first_evlr;
        for _ in 0..evlr.number_of_evlrs {
            endpoint(offset, 60, length)?;
            let raw = at::<_, 60>(input, offset)?;
            let size = u64_at(&raw, 20);
            metadata = memory::add(metadata, size.saturating_mul(2))?;
            bounded(metadata, memory::NATIVE_METADATA_BYTES, "EVLR payload")?;
            offset = endpoint(endpoint(offset, 60, length)?, size, length)?;
        }
    }
    if compressed {
        let zip = zip.ok_or_else(|| malformed("compressed file has no LASzip metadata"))?;
        return validate_zip(
            input,
            &zip,
            point_offset,
            record_size,
            points,
            length,
            metadata,
        );
    }
    Ok(None)
}

/// Checks the LASzip VLR payload `zip` and the chunk/layer structure it implies, bounding the
/// arithmetic-model and layer-buffer memory `laz` will allocate. `metadata` is the bytes
/// already charged for headers. Compressor 1 is pointwise, 2 chunked, 3 layered (LAS 1.4).
fn validate_zip<R: Read + Seek>(
    input: &mut R,
    zip: &[u8],
    point_offset: u64,
    record_size: u64,
    points: u64,
    length: u64,
    metadata: u64,
) -> SurfaceResult<Option<ParallelLayout>> {
    if zip.len() < 34 {
        return Err(malformed("short LASzip metadata"));
    }
    let items = usize::from(u16_at(zip, 32));
    if zip.len() != 34 + items * 6 || items > 5 {
        return Err(malformed("invalid LASzip item count"));
    }
    let compressor = u16_at(zip, 0);
    let mut layers = 0usize;
    let mut extra = 0usize;
    let mut size = 0u64;
    let mut kinds = 0u32;
    for item in zip[34..].as_chunks::<6>().0 {
        let kind = u16_at(item, 0);
        let bytes = usize::from(u16_at(item, 2));
        let expected = match kind {
            0 | 14 if bytes > 0 => bytes,
            6 => 20,
            7 => 8,
            8 => 6,
            9 => 29,
            10 => 30,
            11 => 6,
            12 => 8,
            13 => 29,
            _ => return Err(malformed("invalid LASzip item type")),
        };
        if bytes != expected || kinds & (1 << kind) != 0 {
            return Err(malformed("inconsistent or duplicate LASzip item"));
        }
        kinds |= 1 << kind;
        size += bytes as u64;
        layers += match kind {
            10 => 9,
            11 | 13 => 1,
            12 => 2,
            14 => bytes,
            _ => 0,
        };
        if kind == 0 || kind == 14 {
            extra += bytes;
        }
    }
    if size != record_size {
        return Err(malformed(
            "LASzip item sizes differ from the LAS point length",
        ));
    }
    // Four scanner contexts, integer-decompressor models and byte models are
    // allocated lazily by laz. This allowance is deliberately conservative.
    let models = memory::add(
        items as u64 * 8 * 1024 * 1024,
        memory::mul(extra, 256 * 1024)?,
    )?;
    bounded(models, memory::NATIVE_CODEC_BYTES, "arithmetic models")?;
    if compressor == 1 {
        return Ok(None);
    } // pointwise, no chunk/layer buffers
    if compressor != 2 && compressor != 3 {
        return Err(malformed("unsupported LASzip compressor"));
    }
    let pointer = at::<_, 8>(input, point_offset)?;
    let mut table_offset = i64::from_le_bytes(pointer);
    if table_offset <= point_offset as i64 {
        if length < 8 {
            return Err(malformed("missing LAZ chunk table offset"));
        }
        table_offset = i64::from_le_bytes(at::<_, 8>(input, length - 8)?);
    }
    let mut maxima = try_filled_vec(layers, 0u64)?;
    if table_offset <= point_offset as i64 {
        // Layered streams can omit the table: their own layer lengths locate
        // the next chunk without decoding points. Fixed pointwise streams have
        // no variable allocation claims to validate here.
        if compressor == 3 {
            let mut start = memory::add(point_offset, 8)?;
            let mut remaining = points;
            while remaining != 0 {
                let (end, count) =
                    validate_layers(input, start, record_size, length, &mut maxima, models)?;
                if count == 0 || count > remaining {
                    return Err(malformed("invalid streamed LAZ chunk point count"));
                }
                start = end;
                remaining -= count;
            }
        } else if u32_at(zip, 12) == 0 || u32_at(zip, 12) == u32::MAX {
            return Err(malformed("variable LAZ chunks require a chunk table"));
        }
        return Ok(None);
    }
    let table_offset = table_offset as u64;
    endpoint(table_offset, 8, length)?;
    let raw = at::<_, 8>(input, table_offset)?;
    let count = u32_at(&raw, 4);
    bounded(
        memory::add(metadata, u64::from(count) * 32)?,
        memory::NATIVE_METADATA_BYTES,
        "chunk table",
    )?;
    if u32_at(&raw, 0) != 0 {
        return Err(malformed("unsupported LAZ chunk table version"));
    }
    let vlr = laz::LazVlr::read_from(zip).map_err(malformed)?;
    input
        .seek(SeekFrom::Start(point_offset))
        .map_err(malformed)?;
    let table = laz::laszip::ChunkTable::read_from(&mut *input, &vlr).map_err(malformed)?;
    let mut start = memory::add(point_offset, 8)?;
    let mut remaining = points;
    let mut max_chunk_points = 0;
    let mut min_chunk_points = u64::MAX;
    let mut max_chunk_bytes = 0;
    for entry in table.as_ref() {
        max_chunk_points = max_chunk_points.max(entry.point_count);
        min_chunk_points = min_chunk_points.min(entry.point_count);
        max_chunk_bytes = max_chunk_bytes.max(entry.byte_count);
        let end = endpoint(start, entry.byte_count, table_offset)?;
        if entry.point_count == 0 || entry.byte_count == 0 {
            return Err(malformed("empty LAZ chunk"));
        }
        let expected = entry.point_count.min(remaining);
        if compressor == 3 {
            let (layer_end, layer_count) =
                validate_layers(input, start, record_size, end, &mut maxima, models)?;
            if layer_end != end || layer_count != expected {
                return Err(malformed("LAZ layer lengths/count differ from chunk table"));
            }
        }
        remaining = remaining.saturating_sub(entry.point_count);
        start = end;
    }
    if remaining != 0 {
        return Err(malformed("LAZ chunk table does not cover declared points"));
    }
    Ok(Some(ParallelLayout {
        record_size,
        max_chunk_points,
        min_chunk_points,
        max_chunk_bytes,
        encoded_bytes: table_offset.saturating_sub(point_offset),
        chunks: table.len(),
    }))
}

/// Validates one layered chunk starting at `start` (record, point count, then per-layer
/// sizes) against `end`. Tracks the largest size seen per layer in `maxima` across chunks.
/// Returns `(chunk_end, point_count)`.
pub(super) fn validate_layers<R: Read + Seek>(
    input: &mut R,
    start: u64,
    record_size: u64,
    end: u64,
    maxima: &mut [u64],
    models: u64,
) -> SurfaceResult<(u64, u64)> {
    let header_end = endpoint(
        start,
        memory::add(record_size, 4 + maxima.len() as u64 * 4)?,
        end,
    )?;
    let raw = at::<_, 4>(input, memory::add(start, record_size)?)?;
    let count = u64::from(u32_at(&raw, 0));
    let mut encoded = 0u64;
    let mut retained = models;
    for maximum in maxima {
        let mut size = [0; 4];
        input.read_exact(&mut size).map_err(io_failure)?;
        let size = u64::from(u32::from_le_bytes(size));
        encoded = memory::add(encoded, size)?;
        *maximum = (*maximum).max(size);
        // laz uses Vec::resize: retained capacity can approach twice the
        // largest layer, and realloc may temporarily retain old + new storage.
        retained = memory::add(retained, maximum.saturating_mul(4))?;
    }
    bounded(
        retained,
        memory::NATIVE_CODEC_BYTES,
        "layer buffers and arithmetic models",
    )?;
    Ok((endpoint(header_end, encoded, end)?, count))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cloud(count: usize, compressed: bool) -> Vec<u8> {
        let mut builder = las::Builder::from((1, 4));
        builder.point_format = las::point::Format::new(6).unwrap();
        builder.point_format.is_compressed = compressed;
        let mut writer = las::Writer::with_options(
            std::io::Cursor::new(Vec::new()),
            builder.into_header().unwrap(),
            las::WriterOptions::default().with_laz_parallelism(las::LazParallelism::No),
        )
        .unwrap();
        for index in 0..count {
            writer
                .write_point(las::Point {
                    x: 0.5,
                    y: 0.5,
                    z: index as f64,
                    classification: las::point::Classification::new(if index % 11 == 0 {
                        7
                    } else {
                        2
                    })
                    .unwrap(),
                    is_withheld: index % 13 == 0,
                    gps_time: Some(0.0),
                    return_number: 1,
                    number_of_returns: 1,
                    ..Default::default()
                })
                .unwrap();
        }
        writer.into_inner().unwrap().into_inner()
    }

    #[test]
    fn point_stream_refuses_unadmitted_projection_buffers() {
        let mut reader = Reader::new(std::io::Cursor::new(cloud(2, false))).unwrap();
        let frame = LocalFrame::centered(0.0, 0.0);
        let result = memory::with_available(memory::native_decode_bytes() - 1, || {
            decode_point_chunks(
                &mut reader,
                DecodeArea {
                    frame: &frame,
                    crs: SourceCrs::WebMercator,
                    rings: &[],
                    crops: &[],
                },
                &AtomicBool::new(false),
                |_| Ok(()),
            )
        });
        assert_eq!(result.unwrap_err().code, SurfaceErrorCode::SurfaceTooLarge);
    }

    #[test]
    fn parallel_codec_admission_counts_models_buffers_and_reallocation() {
        let layout = ParallelLayout {
            record_size: 30,
            max_chunk_points: 50_000,
            min_chunk_points: 50_000,
            max_chunk_bytes: 1024 * 1024,
            encoded_bytes: 10 * 1024 * 1024,
            chunks: 100,
        };
        let smallest = layout.peak(100_000, 4).unwrap();
        assert_eq!(layout.admitted_batch(4, smallest - 1), None);
        assert_eq!(layout.admitted_batch(4, smallest), Some(100_000));
        assert_eq!(
            layout.admitted_batch(4, layout.peak(200_000, 4).unwrap()),
            Some(200_000)
        );
        assert_eq!(layout.admitted_batch(1, u64::MAX), None);
        assert_eq!(
            ParallelLayout {
                max_chunk_points: u64::MAX,
                ..layout
            }
            .admitted_batch(4, u64::MAX),
            None
        );
    }

    #[test]
    fn large_laz_sources_admit_only_the_compressed_window() {
        let layout = ParallelLayout {
            record_size: 30,
            max_chunk_points: 50_000,
            min_chunk_points: 50_000,
            max_chunk_bytes: 2 * 1024 * 1024,
            encoded_bytes: 100 * 1024 * 1024 * 1024,
            chunks: 50_000,
        };
        assert_eq!(
            layout.admitted_batch(8, 2 * 1024 * 1024 * 1024),
            Some(400_000)
        );
    }

    #[test]
    fn parallel_native_bulk_preserves_serial_order_and_chunk_publication() {
        if std::thread::available_parallelism().map_or(1, usize::from) < 2 {
            return;
        }
        let bytes = cloud(100_003, true);
        runtime::with_config(
            runtime::CompileConfig {
                backend: runtime::SurfaceBackend::Cpu,
                workers: 2,
            },
            || {
                runtime::install(&AtomicBool::new(false), || {
                    let frame = LocalFrame::centered(0.0, 0.0);
                    let rings = [vec![(-1.0, -1.0), (2.0, -1.0), (2.0, 2.0), (-1.0, 2.0)]];
                    let crops = [(-1.0, 2.0, -1.0, 2.0)];
                    let mut expected = None;
                    for allowance in [256 * 1024 * 1024, 1024 * 1024 * 1024] {
                        memory::with_exact_available(allowance, || {
                            let mut input = reader(std::io::Cursor::new(bytes.clone())).unwrap();
                            assert_eq!(input.parallel, allowance > 256 * 1024 * 1024);
                            let mut output = Vec::new();
                            let mut chunks = Vec::new();
                            let accepted = decode_point_chunks_scaled(
                                &mut input,
                                DecodeArea {
                                    frame: &frame,
                                    crs: SourceCrs::WebMercator,
                                    rings: &rings,
                                    crops: &crops,
                                },
                                0.3048,
                                &AtomicBool::new(false),
                                |points| {
                                    chunks.push(points.len());
                                    output.extend(points.iter().map(|p| (p.x, p.y, p.z, p.class)));
                                    Ok(())
                                },
                            )
                            .unwrap();
                            assert_eq!(
                                accepted,
                                (0..100_003)
                                    .filter(|index| index % 11 != 0 && index % 13 != 0)
                                    .count() as u64
                            );
                            assert!(
                                chunks[..chunks.len() - 1]
                                    .iter()
                                    .all(|&count| count == memory::CHUNK_POINTS)
                            );
                            if let Some(expected) = &expected {
                                assert_eq!(&(output, chunks), expected);
                            } else {
                                expected = Some((output, chunks));
                            }
                        });
                    }
                    Ok(())
                })
                .unwrap();
            },
        );
    }

    #[test]
    fn parallel_native_cancel_stops_before_the_next_publication() {
        if std::thread::available_parallelism().map_or(1, usize::from) < 2 {
            return;
        }
        let bytes = cloud(100_003, true);
        // `install` runs this closure on a rayon worker. A panic there is printed to the worker's
        // output sink, which belongs to whichever test first created the pool, so the failure
        // would surface with no message. Observe inside, assert on the test thread.
        let observed = runtime::with_config(
            runtime::CompileConfig {
                backend: runtime::SurfaceBackend::Cpu,
                workers: 2,
            },
            || {
                runtime::install(&AtomicBool::new(false), || {
                    // Exact, on the worker that decodes: the process-global decoded-cache limit
                    // (changed by other tests) otherwise decides serial versus parallel.
                    memory::with_exact_available(1024 * 1024 * 1024, || {
                        let mut input = reader(std::io::Cursor::new(bytes)).unwrap();
                        let parallel = input.parallel;
                        let frame = LocalFrame::centered(0.0, 0.0);
                        let rings = [vec![(-1.0, -1.0), (2.0, -1.0), (2.0, 2.0), (-1.0, 2.0)]];
                        let cancel = AtomicBool::new(false);
                        let mut published = 0;
                        let result = decode_point_chunks(
                            &mut input,
                            DecodeArea {
                                frame: &frame,
                                crs: SourceCrs::WebMercator,
                                rings: &rings,
                                crops: &[(-1.0, 2.0, -1.0, 2.0)],
                            },
                            &cancel,
                            |points| {
                                published += points.len();
                                cancel.store(true, Ordering::Relaxed);
                                Ok(())
                            },
                        );
                        Ok((
                            parallel,
                            result.map_err(|e| (e.code, e.to_string())),
                            published,
                        ))
                    })
                })
                .unwrap()
            },
        );
        let (parallel, result, published) = observed;
        assert!(parallel, "the fixture must use the parallel decoder");
        let (code, detail) =
            result.expect_err("a cancel after the first chunk must fail the decode");
        assert_eq!(code, SurfaceErrorCode::Canceled, "{detail}");
        assert_eq!(published, memory::CHUNK_POINTS);
    }
}
