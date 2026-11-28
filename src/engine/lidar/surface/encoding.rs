//! Fallible, capacity-bounded output. Three full-size buffers can coexist:
//! the encoded payload, its shuffle, and the compressBound destination.
use super::*;
use std::io::{self, Seek, SeekFrom, Write};

/// Bounded fallible growth for variable-size metadata. This is separate from
/// the fixed TIFF output so neither serializer can silently grow a Vec.
pub(crate) struct MetadataBuffer {
    bytes: Vec<u8>,
    limit: usize,
}
impl MetadataBuffer {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }
    pub(crate) fn into_inner(self) -> Vec<u8> {
        self.bytes
    }
}
impl Write for MetadataBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let needed = self
            .bytes
            .len()
            .checked_add(bytes.len())
            .filter(|&n| n <= self.limit)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "LiDAR metadata exceeds its admitted capacity",
                )
            })?;
        if needed > self.bytes.capacity() {
            let capacity = needed
                .max(self.bytes.capacity().saturating_mul(2))
                .max(1024)
                .min(self.limit);
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(|e| io::Error::new(io::ErrorKind::OutOfMemory, e))?;
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Fixed-capacity in-memory file for the TIFF encoder. Capacity is allocated (and admitted)
/// up front from the sample count, so a write past it is an error rather than a `Vec` growth.
pub(super) struct TiffBuffer {
    data: Vec<u8>,
    position: usize,
    length: usize,
}

impl TiffBuffer {
    pub(super) fn new(samples: usize, bytes_per_sample: usize) -> SurfaceResult<Self> {
        let limit = samples
            .checked_mul(bytes_per_sample)
            .and_then(|n| n.checked_add(4096))
            .ok_or_else(|| memory::too_large("encoded TIFF size overflowed"))?;
        Ok(Self {
            data: try_filled_vec(limit, 0)?,
            position: 0,
            length: 0,
        })
    }
    pub(super) fn into_inner(mut self) -> Vec<u8> {
        self.data.truncate(self.length);
        self.data
    }
}
impl Write for TiffBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let end = self
            .position
            .checked_add(bytes.len())
            .filter(|&end| end <= self.data.len())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "TIFF exceeded its admitted output capacity",
                )
            })?;
        self.data[self.position..end].copy_from_slice(bytes);
        self.position = end;
        self.length = self.length.max(end);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Seek for TiffBuffer {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(n) => i128::from(n),
            SeekFrom::End(n) => self.length as i128 + i128::from(n),
            SeekFrom::Current(n) => self.position as i128 + i128::from(n),
        };
        if position < 0 || position > self.data.len() as i128 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "TIFF seek exceeds output capacity",
            ));
        }
        self.position = position as usize;
        Ok(self.position as u64)
    }
}

/// Same four-byte shuffle and level-nine zstd envelope as terrain::blob.
/// Incompressible output borrows the original; it never makes a fourth copy.
///
/// Writes atomically to `path` and returns the number of bytes written. Output that does not
/// shrink below 90% of the input is stored as the raw bytes instead of compressed.
pub(crate) fn write_blob(path: &Path, bytes: &[u8]) -> SurfaceResult<u64> {
    let compression = compiler::span(compiler::BuildStage::EncodeCompress, bytes.len() as u64, 1);
    memory::admit_bytes(memory::add(
        memory::mul(bytes.len(), 4)?,
        memory::NATIVE_CODEC_BYTES,
    )?)?;
    let io_error = |error: io::Error| {
        SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("could not write {}: {error}", path.display()),
        )
    };
    // Byte-plane shuffle (all first bytes, then all second bytes, ...) groups the similar
    // bytes of 4-byte values so zstd compresses them better; a ragged tail is copied as-is.
    let mut shuffled = try_filled_vec(bytes.len(), 0u8)?;
    let groups = bytes.len() / 4;
    for lane in 0..4 {
        for group in 0..groups {
            shuffled[lane * groups + group] = bytes[group * 4 + lane];
        }
    }
    shuffled[groups * 4..].copy_from_slice(&bytes[groups * 4..]);
    let mut packed = try_filled_vec(zstd::zstd_safe::compress_bound(bytes.len()), 0u8)?;
    let mut compressor = zstd::bulk::Compressor::new(9).map_err(|e| {
        memory::too_large(format!(
            "could not initialize bounded surface compressor: {e}"
        ))
    })?;
    let length = compressor
        .compress_to_buffer(&shuffled, &mut packed[..])
        .map_err(io_error)?;
    let output = if length as u64 >= (bytes.len() as u64).saturating_mul(90) / 100 {
        bytes
    } else {
        &packed[..length]
    };
    drop(compression);
    let _write = compiler::span(compiler::BuildStage::Write, output.len() as u64, 1);
    super::super::cache::write_bytes_atomically(path, output).map_err(io_error)?;
    Ok(output.len() as u64)
}
