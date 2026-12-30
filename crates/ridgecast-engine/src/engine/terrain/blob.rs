//! Compression at rest for cached terrain rasters.
//!
//! USGS exportImage tiles arrive as uncompressed 32-bit float GeoTIFFs and
//! SRTM as raw big-endian 16-bit `.hgt`, both stored exactly as delivered and
//! both highly compressible. Measured over a real 39 GB terrain cache:
//!
//! | source                   | on disk | after |
//! |--------------------------|---------|-------|
//! | 3DEP exportImage (float) | 18.7 GB | 47.5% |
//! | SRTM `.hgt`              |  6.1 GB | 23.2% |
//! | 3DEP 1/3-arcsec bulk     | 12.6 GB | 94.3% |
//! | Copernicus GLO-30        |  1.6 GB | 99.3% |
//!
//! The last two are Cloud Optimized GeoTIFFs, compressed by the provider
//! already; `MIN_GAIN_PERCENT` leaves them alone. The rest gives back about
//! 14 GB of 39.
//!
//! # Why an envelope rather than TIFF's own compression
//!
//! Most of the win comes from the byte shuffle, not the algorithm. Compressing
//! a float raster whole gives ~70% of stored; de-interleaving the four bytes
//! of each float first gives ~48%, because a column of exponent bytes is
//! nearly constant while the raw stream looks like noise. TIFF expresses that
//! as predictor 3, which the `tiff` crate's *encoder* does not implement (its
//! decoder does). Re-encoding through the crate would therefore cost the
//! shuffle, which is most of the benefit. These files also arrive from a
//! server rather than being written by us, so they must be re-encoded on
//! receipt either way -- an envelope is both cheaper and lossless, preserving
//! the delivered bytes exactly.
//!
//! # Why zstd rather than LZMA
//!
//! Measured on the same cache, with the shuffle applied to both:
//!
//! | codec  | size  | write     | read      |
//! |--------|-------|-----------|-----------|
//! | zstd-9 | 31.5% |  288 MB/s | 2539 MB/s |
//! | lzma-6 | 29.6% |   11 MB/s |   88 MB/s |
//!
//! (that sample drew only uncompressed tiles, so the ratios are better than
//! the cache-wide figures above; the comparison between the two codecs is the
//! point)
//!
//! LZMA buys under two points of ratio for 29x the read cost. This is a read
//! cache on the path of every propagation calculation, so zstd wins on the
//! only axis that is felt.
//!
//! Point clouds are excluded deliberately: `.laz` is already an entropy-coded
//! format and compresses to 99.9%, so wrapping it would spend CPU to save
//! nothing.

use rayon::prelude::*;
use std::io::{self, Read, Write};
use std::path::Path;

/// First bytes of a zstd frame, and so the marker that a cached file is
/// wrapped rather than stored verbatim.
///
/// Detecting the format from content rather than from a suffix keeps every
/// cache path unchanged: tile file names encode their own bounds and are
/// parsed by the inventory and the tile manager, and a second extension would
/// have to be threaded through all of it. It also means a cache written by an
/// older build keeps working with no migration -- the bytes simply are not a
/// zstd frame, and are returned as they are.
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// Compression level. 9 sits at the knee: level 3 is twice as fast to write
/// and gives up a point of ratio, level 19 costs 17x the write time for one
/// further point.
const LEVEL: i32 = 9;

/// Smallest share of a file that compression must remove for the result to be
/// kept, as a percentage of the original.
///
/// Not every cached raster is raw. USGS exportImage tiles and SRTM `.hgt` are
/// uncompressed and fall to roughly half and a quarter respectively, but the
/// 1/3-arcsec bulk tiles and the Copernicus tiles are Cloud Optimized GeoTIFFs
/// that are deflate-compressed already and yield 94% and 99%. Storing those
/// wrapped would rewrite gigabytes and add a decompression pass to every read
/// in exchange for almost nothing, so they are left exactly as delivered.
const MIN_GAIN_PERCENT: u64 = 10;

/// Bytes per shuffle plane, matching the 4-byte floats these rasters hold.
///
/// A `.hgt` file is 2-byte samples and would suit a width of 2, but measuring
/// showed plain zstd already beating a 2-byte shuffle on that data, so one
/// width serves both and the header stays free of a format field.
const SHUFFLE_WIDTH: usize = 4;

/// Matches the largest supported GeoTIFF decode/download budget. Format
/// consumers should pass a tighter limit when their tile shape is known.
pub(super) const MAX_BLOB_BYTES: usize = 2 * 1024 * 1024 * 1024;

/// Current level-9 envelopes use a 4 MiB window. Leave ample headroom for
/// existing caches while bounding the decoder's independent history buffer.
const MAX_WINDOW_LOG: u32 = 25; // 32 MiB

/// Minimum number of 4-byte groups before parallelizing shuffle/unshuffle.
const PARALLEL_SHUFFLE_GROUPS: usize = 64 * 1024;

/// De-interleaves every `SHUFFLE_WIDTH`-byte group so like-valued bytes sit
/// together: all the first bytes, then all the second, and so on.
///
/// Consecutive elevation samples differ in their low bytes and rarely in their
/// exponent, so gathering each position into its own run turns most of the
/// file into long stretches of near-constant bytes.
fn shuffle(bytes: &[u8]) -> Vec<u8> {
    let groups = bytes.len() / SHUFFLE_WIDTH;
    let tail = groups * SHUFFLE_WIDTH;
    let mut out = vec![0u8; bytes.len()];
    let (body, out_tail) = out.split_at_mut(tail);
    let (p0, rest) = body.split_at_mut(groups);
    let (p1, rest) = rest.split_at_mut(groups);
    let (p2, p3) = rest.split_at_mut(groups);
    let src_body = &bytes[..tail];

    if groups >= PARALLEL_SHUFFLE_GROUPS {
        const CHUNK_GROUPS: usize = 16 * 1024;
        p0.par_chunks_mut(CHUNK_GROUPS)
            .zip(p1.par_chunks_mut(CHUNK_GROUPS))
            .zip(p2.par_chunks_mut(CHUNK_GROUPS))
            .zip(p3.par_chunks_mut(CHUNK_GROUPS))
            .zip(src_body.par_chunks(CHUNK_GROUPS * SHUFFLE_WIDTH))
            .for_each(|((((c0, c1), c2), c3), src)| {
                let n = c0.len();
                let mut i = 0;
                while i < n {
                    let base = i * SHUFFLE_WIDTH;
                    c0[i] = src[base];
                    c1[i] = src[base + 1];
                    c2[i] = src[base + 2];
                    c3[i] = src[base + 3];
                    i += 1;
                }
            });
    } else {
        let mut i = 0;
        while i < groups {
            let base = i * SHUFFLE_WIDTH;
            p0[i] = src_body[base];
            p1[i] = src_body[base + 1];
            p2[i] = src_body[base + 2];
            p3[i] = src_body[base + 3];
            i += 1;
        }
    }
    // A trailing partial group is copied through: it is at most three bytes,
    // and special-casing it would only add a way to get the inverse wrong.
    out_tail.copy_from_slice(&bytes[tail..]);
    out
}

/// Exact inverse of [`shuffle`].
fn unshuffle(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let groups = bytes.len() / SHUFFLE_WIDTH;
    let tail = groups * SHUFFLE_WIDTH;
    let mut out = Vec::new();
    out.try_reserve_exact(bytes.len())
        .map_err(io::Error::other)?;
    out.resize(bytes.len(), 0);

    let (planes, src_tail) = bytes.split_at(tail);
    let (p0, rest) = planes.split_at(groups);
    let (p1, rest) = rest.split_at(groups);
    let (p2, p3) = rest.split_at(groups);
    let (dst_body, dst_tail) = out.split_at_mut(tail);

    if groups >= PARALLEL_SHUFFLE_GROUPS {
        const CHUNK_GROUPS: usize = 16 * 1024;
        dst_body
            .par_chunks_mut(CHUNK_GROUPS * SHUFFLE_WIDTH)
            .zip(p0.par_chunks(CHUNK_GROUPS))
            .zip(p1.par_chunks(CHUNK_GROUPS))
            .zip(p2.par_chunks(CHUNK_GROUPS))
            .zip(p3.par_chunks(CHUNK_GROUPS))
            .for_each(|((((dst, c0), c1), c2), c3)| {
                let n = c0.len();
                let mut i = 0;
                while i < n {
                    let base = i * SHUFFLE_WIDTH;
                    dst[base] = c0[i];
                    dst[base + 1] = c1[i];
                    dst[base + 2] = c2[i];
                    dst[base + 3] = c3[i];
                    i += 1;
                }
            });
    } else {
        let mut i = 0;
        while i < groups {
            let base = i * SHUFFLE_WIDTH;
            dst_body[base] = p0[i];
            dst_body[base + 1] = p1[i];
            dst_body[base + 2] = p2[i];
            dst_body[base + 3] = p3[i];
            i += 1;
        }
    }
    dst_tail.copy_from_slice(src_tail);
    Ok(out)
}

/// True when `bytes` opens with a zstd frame, and so was written by this
/// module rather than delivered by a provider.
pub fn is_compressed(bytes: &[u8]) -> bool {
    bytes.len() >= ZSTD_MAGIC.len() && bytes[..ZSTD_MAGIC.len()] == ZSTD_MAGIC
}

/// Wraps `bytes` for storage. Returns them untouched when compression does not
/// pay, so a cache never grows by being compressed.
pub fn compress(bytes: &[u8]) -> io::Result<Vec<u8>> {
    Ok(compress_if_beneficial(bytes)?.unwrap_or_else(|| bytes.to_vec()))
}

/// Returns a new envelope only when it earns its storage and decoding cost.
/// Compaction must distinguish this from the unchanged first-write fallback.
fn compress_if_beneficial(bytes: &[u8]) -> io::Result<Option<Vec<u8>>> {
    // An existing envelope must not gain another shuffle or zstd layer.
    if is_compressed(bytes) {
        return Ok(None);
    }
    let packed = zstd::stream::encode_all(shuffle(bytes).as_slice(), LEVEL)?;
    let worth_keeping = (bytes.len() as u64).saturating_mul(100 - MIN_GAIN_PERCENT) / 100;
    if packed.len() as u64 >= worth_keeping {
        return Ok(None);
    }
    Ok(Some(packed))
}

/// Undoes [`compress`]. Bytes that are not a zstd frame are returned as they
/// are, which is what makes a cache written by an older build still readable.
pub fn decompress(bytes: Vec<u8>) -> io::Result<Vec<u8>> {
    decompress_with_limit(bytes, MAX_BLOB_BYTES)
}

/// Unwraps under an explicit byte budget, for both verbatim and compressed
/// representations. The budget cannot exceed the shared GeoTIFF maximum.
pub fn decompress_with_limit(bytes: Vec<u8>, max_bytes: usize) -> io::Result<Vec<u8>> {
    let max_bytes = max_bytes.min(MAX_BLOB_BYTES);
    if bytes.len() > max_bytes {
        return Err(size_limit_error());
    }
    if !is_compressed(&bytes) {
        return Ok(bytes);
    }
    let decoded = {
        let mut decoder = zstd::stream::Decoder::new(bytes.as_slice())?;
        decoder.window_log_max(MAX_WINDOW_LOG)?;
        read_limited(&mut decoder, max_bytes)?
    };
    // Release the stored representation before allocating the inverse shuffle.
    // Both decoded buffers are bounded and fallibly allocated. Keeping the
    // linear transpose avoids a costly in-place permutation for bulk rasters.
    drop(bytes);
    unshuffle(&decoded)
}

/// Reads a cached file, transparently unwrapping it.
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    read_with_limit(path, MAX_BLOB_BYTES)
}

/// Bounds the stored file as well as its expanded representation. Check the
/// open file's metadata before allocating, and retain the stream limit to
/// handle a file that grows after that check.
pub fn read_with_limit(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    let max_bytes = max_bytes.min(MAX_BLOB_BYTES);
    let mut file = crate::offline_verification::open_source(path)?;
    let file_len = file.metadata()?.len();
    if file_len > max_bytes as u64 {
        return Err(size_limit_error());
    }
    let initial_capacity = usize::try_from(file_len)
        .unwrap_or(max_bytes)
        .min(max_bytes);
    decompress_with_limit(
        read_limited_with_hint(&mut file, max_bytes, initial_capacity)?,
        max_bytes,
    )
}

pub(super) fn size_limit_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "terrain blob exceeds byte limit",
    )
}

/// Read at most the budget plus one probe byte, with fallible capacity growth
/// capped at the budget. Also used for gzip HGT.
pub(super) fn read_limited(reader: &mut impl Read, max_bytes: usize) -> io::Result<Vec<u8>> {
    read_limited_with_hint(reader, max_bytes, 0)
}

pub(super) fn read_limited_with_hint(
    reader: &mut impl Read,
    max_bytes: usize,
    initial_capacity: usize,
) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let initial_capacity = initial_capacity.min(max_bytes);
    if initial_capacity > 0 {
        bytes
            .try_reserve_exact(initial_capacity)
            .map_err(io::Error::other)?;
    }
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let remaining = max_bytes - bytes.len();
        let request = chunk.len().min(remaining.saturating_add(1));
        let count = match reader.read(&mut chunk[..request]) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            return Ok(bytes);
        }
        if count > remaining {
            return Err(size_limit_error());
        }
        if bytes.capacity() - bytes.len() < count {
            let capacity = bytes
                .capacity()
                .saturating_mul(2)
                .max(bytes.len() + count)
                .min(max_bytes);
            bytes
                .try_reserve_exact(capacity - bytes.len())
                .map_err(io::Error::other)?;
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
}

/// Writes `bytes` to `path` compressed, via a temporary file so a crash or a
/// full disk cannot leave a half-written tile behind. Returns the bytes stored on disk, which
/// equal `bytes.len()` when compression did not pay.
///
/// The temporary name ends in `.tmp`, which the disk budget already knows to
/// neither measure nor evict.
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<u64> {
    let packed = compress(bytes)?;
    write_packed(path, &packed)
}

/// Publishes an already selected representation without recompressing it.
fn write_packed(path: &Path, packed: &[u8]) -> io::Result<u64> {
    let temporary = path.with_extension("blob.tmp");
    {
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(packed)?;
        file.sync_all()?;
    }
    // Like config::write_settings_atomically, close then rename over the
    // destination (also supported on Windows). Never delete the old tile:
    // a failed publication must leave its bytes and identity intact.
    match std::fs::rename(&temporary, path) {
        Ok(()) => Ok(packed.len() as u64),
        Err(err) => {
            let _ = std::fs::remove_file(&temporary);
            Err(err)
        }
    }
}

/// Compresses a file already on disk, leaving it alone when it is wrapped
/// already or would not shrink. Returns the bytes saved (0 when untouched, in which case the
/// file and its mtime are not rewritten). Reads the whole file and compresses at level 9, so
/// call it from maintenance workers, never the UI thread.
pub fn compact(path: &Path) -> io::Result<u64> {
    let mut head = [0u8; ZSTD_MAGIC.len()];
    let read_head = std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut head));
    if read_head.is_ok() && is_compressed(&head) {
        return Ok(0);
    }
    let original = std::fs::read(path)?;
    let Some(packed) = compress_if_beneficial(&original)? else {
        return Ok(0);
    };
    let before = original.len() as u64;
    let after = write_packed(path, &packed)?;
    Ok(before.saturating_sub(after))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_excessive_zstd_window_before_decoding() {
        // Empty, valid frame with an explicit 64 MiB window. No large test
        // payload is needed to exercise the decoder's memory request.
        let frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x80, 0x01, 0x00, 0x00];
        assert!(decompress(frame).is_err());
    }

    #[test]
    fn decoded_limit_is_inclusive_for_known_and_unknown_frame_sizes() {
        let original = vec![42; 513];
        let shuffled = shuffle(&original);
        // The bulk encoder declares a size; the streaming encoder used by
        // existing caches has no pledged content size.
        for packed in [
            zstd::bulk::compress(&shuffled, 1).unwrap(),
            zstd::stream::encode_all(shuffled.as_slice(), LEVEL).unwrap(),
        ] {
            assert_eq!(
                decompress_with_limit(packed.clone(), 513).unwrap(),
                original
            );
            assert_eq!(
                decompress_with_limit(packed, 512).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn concatenated_frames_share_one_decoded_budget() {
        let mut packed = zstd::stream::encode_all(&[0u8; 300][..], LEVEL).unwrap();
        packed.extend(zstd::stream::encode_all(&[0u8; 300][..], LEVEL).unwrap());
        assert_eq!(
            decompress_with_limit(packed.clone(), 600).unwrap(),
            [0; 600]
        );
        assert!(decompress_with_limit(packed, 599).is_err());
    }

    #[test]
    fn malformed_and_truncated_frames_are_rejected() {
        assert!(decompress(ZSTD_MAGIC.to_vec()).is_err());
        let mut packed = compress(&terrain_like()).unwrap();
        packed.pop();
        assert!(decompress(packed).is_err());
        let mut packed = compress(&terrain_like()).unwrap();
        packed.extend_from_slice(b"invalid trailing frame");
        assert!(decompress(packed).is_err());
    }

    #[test]
    fn cached_raw_and_wrapped_files_obey_the_same_limit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tile.tif");
        let original = vec![42; 513];
        for stored in [original.clone(), compress(&original).unwrap()] {
            std::fs::write(&path, &stored).unwrap();
            assert_eq!(read_with_limit(&path, 513).unwrap(), original);
            assert!(read_with_limit(&path, 512).is_err());
        }
        assert!(decompress_with_limit(original, 512).is_err());
    }

    #[test]
    fn bounded_reader_stops_after_one_overflow_probe_byte() {
        let mut input = io::Cursor::new([0; 1024]);
        assert!(read_limited(&mut input, 100).is_err());
        assert_eq!(input.position(), 101);
        let bytes = read_limited(&mut io::Cursor::new([42; 100]), 100).unwrap();
        assert_eq!(bytes, [42; 100]);
        assert!(bytes.capacity() <= 100);
        assert!(read_limited(&mut io::empty(), 0).unwrap().is_empty());
        let bytes = read_limited(&mut io::repeat(42).take(65_537), 65_537).unwrap();
        assert_eq!(bytes, vec![42; 65_537]);
        assert!(bytes.capacity() <= 65_537);
    }

    fn noise() -> Vec<u8> {
        let mut state = 0x1234_5678_u32;
        (0..65_536)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect()
    }

    // An offline fixture with the same TIFF-level deflate encoding used by
    // providers. It is synthetic, not a downloaded COG or a timing benchmark.
    fn deflate_tiff() -> Vec<u8> {
        use tiff::encoder::{Compression, TiffEncoder, colortype::Gray8};
        let pixels = noise();
        let mut encoded = io::Cursor::new(Vec::new());
        TiffEncoder::new(&mut encoded)
            .unwrap()
            .with_compression(Compression::Deflate(Default::default()))
            .write_image::<Gray8>(256, 256, &pixels)
            .unwrap();
        let encoded = encoded.into_inner();
        let mut decoder = tiff::decoder::Decoder::new(io::Cursor::new(&encoded)).unwrap();
        let tiff::decoder::DecodingResult::U8(decoded) = decoder.read_image().unwrap() else {
            panic!("expected grayscale pixels");
        };
        assert_eq!(decoded, pixels);
        encoded
    }

    fn set_old_mtime(path: &Path) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000))
            .unwrap();
    }

    fn assert_unchanged_compaction(path: &Path) {
        let original = std::fs::read(path).unwrap();
        let metadata = std::fs::metadata(path).unwrap();
        let temporary = path.with_extension("blob.tmp");
        let sentinel = std::fs::read(&temporary).unwrap();
        for _ in 0..2 {
            assert_eq!(compact(path).unwrap(), 0);
            assert_eq!(std::fs::read(path).unwrap(), original);
            assert_eq!(std::fs::metadata(path).unwrap().len(), metadata.len());
            assert_eq!(
                std::fs::metadata(path).unwrap().modified().unwrap(),
                metadata.modified().unwrap(),
                "unchanged compaction must not republish the tile"
            );
            assert_eq!(
                std::fs::read(&temporary).unwrap(),
                sentinel,
                "unchanged compaction must not even write a temporary payload"
            );
        }
    }

    #[test]
    fn unchanged_compaction_survives_restart() {
        const CHILD_PATH: &str = "RIDGECAST_TEST_UNCHANGED_COMPACTION_PATH";
        if let Some(path) = std::env::var_os(CHILD_PATH) {
            assert_unchanged_compaction(Path::new(&path));
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        let mut barely = noise();
        barely.extend_from_slice(&[0; 4096]);
        let packed = zstd::stream::encode_all(shuffle(&barely).as_slice(), LEVEL).unwrap();
        assert!(packed.len() < barely.len());
        assert!(packed.len() * 100 > barely.len() * 90);
        for (name, original) in [
            ("noise.tif", noise()),
            ("deflate.tif", deflate_tiff()),
            ("below-threshold.tif", barely),
            ("wrapped.tif", compress(&terrain_like()).unwrap()),
            ("empty.tif", Vec::new()),
            ("short.tif", vec![1, 2, 3]),
        ] {
            assert_eq!(compress(&original).unwrap(), original, "{name}");
            let path = directory.path().join(name);
            std::fs::write(&path, &original).unwrap();
            set_old_mtime(&path);
            std::fs::write(path.with_extension("blob.tmp"), b"must stay untouched").unwrap();
            assert_unchanged_compaction(&path);

            // Start a fresh process: this must not depend on a remembered
            // decision in a previous maintenance pass or application session.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "engine::terrain::blob::tests::unchanged_compaction_survives_restart",
                    "--nocapture",
                ])
                .env(CHILD_PATH, &path)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{name}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            assert_unchanged_compaction(&path);
        }
    }

    #[test]
    fn first_write_still_publishes_unchanged_bytes_and_replacements() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tile.tif");
        let original = noise();
        assert_eq!(write(&path, &original).unwrap(), original.len() as u64);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        let mut replacement = original;
        replacement[0] ^= 1;
        assert_eq!(
            write(&path, &replacement).unwrap(),
            replacement.len() as u64
        );
        assert_eq!(read(&path).unwrap(), replacement);
    }

    #[cfg(windows)]
    #[test]
    fn unchanged_compaction_needs_no_write_or_delete_access() {
        use std::os::windows::fs::OpenOptionsExt;
        let directory = tempfile::tempdir().unwrap();
        for (name, original) in [("noise.tif", noise()), ("deflate.tif", deflate_tiff())] {
            let path = directory.path().join(name);
            std::fs::write(&path, &original).unwrap();
            set_old_mtime(&path);
            let temporary = path.with_extension("blob.tmp");
            std::fs::write(&temporary, b"must stay untouched").unwrap();
            // FILE_SHARE_READ only: any write, deletion, or replacement of
            // either file fails in the OS, even when it would preserve length.
            let _tile_lock = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&path)
                .unwrap();
            let _temporary_lock = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&temporary)
                .unwrap();
            assert_unchanged_compaction(&path);
        }
    }

    #[cfg(windows)]
    #[test]
    fn failed_compaction_publication_preserves_the_original_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tile.tif");
        let original = terrain_like();
        std::fs::write(&path, &original).unwrap();
        set_old_mtime(&path);
        let metadata = std::fs::metadata(&path).unwrap();
        let temporary = path.with_extension("blob.tmp");
        std::fs::write(&temporary, []).unwrap();
        // Permit writing/syncing the temporary file, but deny deleting or
        // renaming it. This injects an actual OS failure at publication, after
        // the old implementation would already have deleted the destination.
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3) // FILE_SHARE_READ | FILE_SHARE_WRITE
            .open(&temporary)
            .unwrap();
        assert!(compact(&path).is_err());
        let staged = std::fs::read(&temporary).unwrap();
        assert!(is_compressed(&staged));
        assert!(staged.len() < original.len());
        assert_eq!(decompress(staged).unwrap(), original);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), metadata.len());
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            metadata.modified().unwrap()
        );
        drop(lock);
        assert!(compact(&path).unwrap() > 0, "retry must still publish");
        assert_eq!(read(&path).unwrap(), original);
        assert!(!temporary.exists());
    }

    /// A float raster with the structure real elevation has: smooth, so
    /// neighbouring samples share an exponent.
    fn terrain_like() -> Vec<u8> {
        let mut bytes = Vec::new();
        for index in 0..20_000 {
            let height = 340.0_f32 + (index as f32 / 700.0).sin() * 25.0;
            bytes.extend_from_slice(&height.to_le_bytes());
        }
        bytes
    }

    /// Compresses real cached tiles and decodes them back, so the round trip
    /// is checked against files nobody wrote for a test. Ignored by default;
    /// run with `--ignored` and `RIDGECAST_CACHE_ROOT` set.
    #[test]
    #[ignore]
    fn real_cached_tiles_survive_compression_and_still_decode() {
        let Ok(root) = std::env::var("RIDGECAST_CACHE_ROOT") else {
            eprintln!("set RIDGECAST_CACHE_ROOT to check real tiles");
            return;
        };
        let mut found = Vec::new();
        let mut pending = vec![std::path::PathBuf::from(root)];
        while let Some(directory) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.extension().is_some_and(|e| e == "tif" || e == "hgt") {
                    found.push(path);
                }
            }
        }
        found.sort();
        assert!(!found.is_empty(), "no cached tiles to check");
        // Spread across the whole cache rather than taking the first few. The
        // providers differ in kind: 3DEP ships uncompressed floats, Copernicus
        // ships COGs that are compressed already, and sampling one directory
        // says nothing about the other.
        let stride = (found.len() / 12).max(1);
        let tiles: Vec<_> = found.into_iter().step_by(stride).take(12).collect();

        let (mut before, mut after) = (0u64, 0u64);
        for path in &tiles {
            let original = std::fs::read(path).expect("reads");
            if is_compressed(&original) {
                continue;
            }
            let packed = compress(&original).expect("compresses");
            println!(
                "  {} {} -> {} ({:.1}%)",
                path.display(),
                original.len(),
                packed.len(),
                packed.len() as f64 / original.len() as f64 * 100.0
            );
            before += original.len() as u64;
            after += packed.len() as u64;
            assert_eq!(
                decompress(packed).expect("decompresses"),
                original,
                "{} did not survive the round trip",
                path.display()
            );

            // Decoding is the claim that matters: bytes matching is necessary
            // but a decoder that cannot read them is still a broken cache.
            let scratch = std::env::temp_dir().join("ridgecast-blob-real.tif");
            write(&scratch, &original).expect("writes compressed");
            let bounds = crate::engine::terrain::RasterBounds {
                west: -180.0,
                south: -90.0,
                east: 180.0,
                north: 90.0,
            };
            let from_compressed =
                crate::engine::terrain::geotiff::load_geotiff_tile(&scratch, bounds, "test");
            let from_original =
                crate::engine::terrain::geotiff::load_geotiff_tile(path, bounds, "test");
            match (from_compressed, from_original) {
                (Some(compressed), Some(plain)) => {
                    assert_eq!(compressed.width, plain.width);
                    assert_eq!(compressed.height, plain.height);
                    assert_eq!(
                        compressed.materialize_pixels(),
                        plain.materialize_pixels(),
                        "elevation changed"
                    );
                }
                (None, None) => {}
                _ => panic!("{} decoded differently once compressed", path.display()),
            }
            let _ = std::fs::remove_file(&scratch);
        }
        if before > 0 {
            println!(
                "{} tiles: {before} -> {after} bytes ({:.1}% of stored)",
                tiles.len(),
                after as f64 / before as f64 * 100.0
            );
        }
    }

    #[test]
    fn shuffling_is_exactly_reversible() {
        // Including lengths that are not a whole number of groups: a raster is
        // a whole number of samples, but a TIFF header in front of it is not.
        for length in [0, 1, 3, 4, 5, 7, 8, 1023, 4096] {
            let original: Vec<u8> = (0..length).map(|index| (index % 251) as u8).collect();
            assert_eq!(
                unshuffle(&shuffle(&original)).unwrap(),
                original,
                "a {length}-byte payload did not survive the round trip"
            );
        }
    }

    #[test]
    fn a_raster_survives_the_round_trip_byte_for_byte() {
        // Lossless is not negotiable: these are cached bytes that decode into
        // elevation, and a single flipped byte is a cliff that is not there.
        let original = terrain_like();
        let packed = compress(&original).expect("compresses");
        assert!(is_compressed(&packed));
        assert_eq!(decompress(packed).expect("decompresses"), original);
    }

    #[test]
    fn the_shuffle_is_what_makes_it_worth_doing() {
        // If this ever stops holding, the envelope is not earning its keep and
        // TIFF's own deflate would do as well for less machinery.
        let original = terrain_like();
        let shuffled = zstd::stream::encode_all(shuffle(&original).as_slice(), LEVEL)
            .expect("compresses")
            .len();
        let plain = zstd::stream::encode_all(original.as_slice(), LEVEL)
            .expect("compresses")
            .len();
        assert!(
            shuffled < plain,
            "shuffled to {shuffled} bytes, plain reached {plain}"
        );
    }

    #[test]
    fn a_file_from_an_older_build_is_read_unchanged() {
        // The whole migration story: uncompressed tiles already on disk are
        // not a special case, they are simply bytes that are not a zstd frame.
        let stored = b"II\x2a\x00 pretend this is a GeoTIFF".to_vec();
        assert!(!is_compressed(&stored));
        assert_eq!(decompress(stored.clone()).expect("passes through"), stored);
    }

    #[test]
    fn a_file_that_barely_shrinks_is_left_as_delivered() {
        // A Cloud Optimized GeoTIFF is deflate-compressed already and gives up
        // about 6%. Wrapping it would rewrite the file and add a decompression
        // pass to every read for almost nothing.
        let barely: Vec<u8> = (0..64_000)
            .map(|index: u32| {
                if index.is_multiple_of(16) {
                    0
                } else {
                    (index.wrapping_mul(2_654_435_761) >> 11) as u8
                }
            })
            .collect();
        let packed = compress(&barely).expect("compresses");
        let saving = 100 - packed.len() * 100 / barely.len();
        assert!(
            saving == 0 || saving >= MIN_GAIN_PERCENT as usize,
            "kept a {saving}% saving, under the threshold"
        );
    }

    #[test]
    fn incompressible_data_is_stored_as_it_arrived() {
        // A `.laz` tile is already entropy coded. Wrapping it would spend CPU
        // to make the file bigger.
        let noise: Vec<u8> = (0..8192)
            .map(|index: u32| (index.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let packed = compress(&noise).expect("compresses");
        assert!(packed.len() <= noise.len());
        assert_eq!(decompress(packed).expect("decompresses"), noise);
    }

    #[test]
    fn compacting_twice_leaves_the_file_alone_the_second_time() {
        let directory = std::env::temp_dir().join(format!(
            "ridgecast-blob-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&directory).expect("scratch directory");
        let path = directory.join("tile.tif");
        let original = terrain_like();
        std::fs::write(&path, &original).expect("writes");

        let saved = compact(&path).expect("compacts");
        assert!(saved > 0, "compacting saved nothing");
        assert_eq!(
            saved,
            original.len() as u64 - std::fs::metadata(&path).unwrap().len()
        );
        assert_eq!(read(&path).expect("reads back"), original);

        set_old_mtime(&path);
        std::fs::write(path.with_extension("blob.tmp"), b"must stay untouched").unwrap();
        assert_unchanged_compaction(&path);
        assert_eq!(read(&path).expect("reads back"), original);

        let _ = std::fs::remove_dir_all(&directory);
    }
}
