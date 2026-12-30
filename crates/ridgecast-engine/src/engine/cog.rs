//! Bounded reads of categorical windows from tiled GeoTIFF sources.
//!
//! This module accepts a seekable source, so the same decoder works with a
//! local file, an in-memory test fixture, or a range-backed remote object.
use std::io::{self, Read, Seek, SeekFrom};
use tiff::decoder::{ChunkType, Decoder, DecodingResult};
use tiff::tags::Tag;

/// Expose a palette TIFF's original indices as grayscale bytes. TIFF's palette
/// describes rendering colours; the indices are the categorical values we need.
/// Only the first image directory is modified, and the source is never written.
struct PaletteIndices<R> {
    reader: R,
    patch: Option<(u64, [u8; 2])>,
    position: u64,
}

impl<R: Read + Seek> PaletteIndices<R> {
    fn new(mut reader: R) -> Result<Self, String> {
        let mut header = [0u8; 16];
        reader.read_exact(&mut header).map_err(|e| e.to_string())?;
        let little = match &header[..2] {
            b"II" => true,
            b"MM" => false,
            _ => return Err("invalid TIFF byte order".into()),
        };
        fn word<const N: usize>(s: &[u8], little: bool) -> Result<[u8; N], String> {
            let mut bytes = *s.first_chunk::<N>().ok_or("truncated TIFF field")?;
            if !little {
                bytes.reverse()
            }
            Ok(bytes)
        }
        let magic = u16::from_le_bytes(word(&header[2..4], little)?);
        let (offset, count_size, entry_size, big) = match magic {
            42 => (
                u32::from_le_bytes(word(&header[4..8], little)?) as u64,
                2usize,
                12usize,
                false,
            ),
            43 if u16::from_le_bytes(word(&header[4..6], little)?) == 8
                && header[6..8] == [0, 0] =>
            {
                (
                    u64::from_le_bytes(word(&header[8..16], little)?),
                    8,
                    20,
                    true,
                )
            }
            _ => return Err("unsupported TIFF header".into()),
        };
        if offset < if big { 16 } else { 8 } || offset.checked_add(count_size as u64).is_none() {
            return Err("invalid TIFF directory offset".into());
        }
        reader
            .seek(SeekFrom::Start(offset))
            .map_err(|e| e.to_string())?;
        let mut count_bytes = [0u8; 8];
        reader
            .read_exact(&mut count_bytes[..count_size])
            .map_err(|e| e.to_string())?;
        let count = if big {
            u64::from_le_bytes(word(&count_bytes, little)?)
        } else {
            u16::from_le_bytes(word(&count_bytes, little)?) as u64
        };
        if count > 4096
            || offset
                .checked_add(count_size as u64 + count * entry_size as u64)
                .is_none()
        {
            return Err("TIFF directory exceeds the entry limit".into());
        }
        let mut patch = None;
        let mut entry = [0u8; 20];
        for i in 0..count {
            reader
                .read_exact(&mut entry[..entry_size])
                .map_err(|e| e.to_string())?;
            if u16::from_le_bytes(word(&entry[..2], little)?) == 262
                && u16::from_le_bytes(word(&entry[2..4], little)?) == 3
            {
                let (n, value_offset) = if big {
                    (u64::from_le_bytes(word(&entry[4..12], little)?), 12)
                } else {
                    (u32::from_le_bytes(word(&entry[4..8], little)?) as u64, 8)
                };
                if n == 1
                    && u16::from_le_bytes(word(&entry[value_offset..value_offset + 2], little)?)
                        == 3
                {
                    let pos = offset
                        .checked_add(count_size as u64)
                        .and_then(|v| v.checked_add(i * entry_size as u64))
                        .and_then(|v| v.checked_add(value_offset as u64))
                        .ok_or("invalid TIFF directory offset")?;
                    if patch.is_some() {
                        return Err("duplicate TIFF palette tag".into());
                    }
                    patch = Some((
                        pos,
                        if little {
                            1u16.to_le_bytes()
                        } else {
                            1u16.to_be_bytes()
                        },
                    ));
                }
            }
        }
        reader.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        Ok(Self {
            reader,
            patch,
            position: 0,
        })
    }
}

/// Use the same directory limits for whole-file land cover and remote windows.
pub(crate) fn grayscale_indices(mut data: Vec<u8>) -> Result<Vec<u8>, &'static str> {
    let (offset, value) = PaletteIndices::new(io::Cursor::new(&data))
        .map_err(|_| "Invalid IFD offset")?
        .patch
        .ok_or("PhotometricInterpretation tag (262) with value 3 not found or not modified")?;
    let at = usize::try_from(offset).map_err(|_| "Invalid IFD offset")?;
    *data
        .get_mut(at..)
        .and_then(<[u8]>::first_chunk_mut::<2>)
        .ok_or("Invalid IFD offset")? = value;
    Ok(data)
}

impl<R: Read> Read for PaletteIndices<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.reader.read(out)?;
        if let Some((at, value)) = self.patch {
            for (i, byte) in value.into_iter().enumerate() {
                let pos = at + i as u64;
                if pos >= self.position && pos - self.position < n as u64 {
                    out[(pos - self.position) as usize] = byte;
                }
            }
        }
        self.position = self.position.saturating_add(n as u64);
        Ok(n)
    }
}

impl<R: Seek> Seek for PaletteIndices<R> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.position = self.reader.seek(from)?;
        Ok(self.position)
    }
}

/// Geographic bounds expected of a categorical COG, plus a native pixel
/// rectangle and destination dimensions. Output uses nearest-neighbour samples.
pub(crate) struct U8Window {
    pub bounds: [f64; 4],
    pub source_size: [u32; 2],
    pub pixels: [u32; 4], // left, top, right, bottom, half-open
    pub output: [u32; 2],
}

/// Read an arbitrary reprojected categorical grid while keeping only the
/// requested samples and one decoded native tile in memory. The mapping returns
/// native pixel coordinates, or None for destinations outside the raster.
pub(crate) fn read_projected_u8<R: Read + Seek>(
    reader: R,
    output: [u32; 2],
    mut map: impl FnMut(u32, u32) -> Option<(u32, u32)>,
    canceled: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    let mut decoder = Decoder::new(PaletteIndices::new(reader)?).map_err(|e| e.to_string())?;
    let (width, height) = decoder.dimensions().map_err(|e| e.to_string())?;
    let keys = decoder
        .get_tag_u16_vec(Tag::GeoKeyDirectoryTag)
        .map_err(|e| e.to_string())?;
    let scale = decoder
        .get_tag_f64_vec(Tag::ModelPixelScaleTag)
        .map_err(|e| e.to_string())?;
    let tie = decoder
        .get_tag_f64_vec(Tag::ModelTiepointTag)
        .map_err(|e| e.to_string())?;
    if (width, height) != (190_001, 160_001)
        || decoder.colortype().map_err(|e| e.to_string())? != tiff::ColorType::Gray(8)
        || decoder.get_chunk_type() != ChunkType::Tile
        || !keys
            .get(4..)
            .unwrap_or_default()
            .as_chunks::<4>()
            .0
            .contains(&[3072, 0, 1, 3979])
        || !keys
            .get(4..)
            .unwrap_or_default()
            .as_chunks::<4>()
            .0
            .contains(&[1025, 0, 1, 1])
        || scale.as_slice() != [30.0, 30.0, 0.0]
        || tie.as_slice() != [0.0, 0.0, 0.0, -2_600_010.0, 3_914_940.0, 0.0]
        || decoder.chunk_dimensions() != (512, 512)
    {
        return Err("Canada 2020 raster metadata differs from the expected product".into());
    }
    let count = (output[0] as usize)
        .checked_mul(output[1] as usize)
        .filter(|n| *n > 0 && *n <= 16_000_000)
        .ok_or("output raster exceeds pixel limit")?;
    let across = width.div_ceil(512);
    let chunk_count = across as usize * height.div_ceil(512) as usize;
    // A compressed-row layout costs exactly eight bytes per mapped pixel.
    // Reproject twice to avoid growth overhead from one Vec per chunk.
    let mut offsets = vec![0usize; chunk_count + 1];
    for y in 0..output[1] {
        if canceled() {
            return Err("categorical acquisition canceled".into());
        }
        for x in 0..output[0] {
            if let Some((sx, sy)) = map(x, y).filter(|(sx, sy)| *sx < width && *sy < height) {
                offsets[(sy / 512 * across + sx / 512) as usize + 1] += 1;
            }
        }
    }
    for i in 1..offsets.len() {
        offsets[i] += offsets[i - 1];
    }
    let mut samples = vec![0u64; offsets[chunk_count]];
    let mut positions = offsets[..chunk_count].to_vec();
    for y in 0..output[1] {
        if canceled() {
            return Err("categorical acquisition canceled".into());
        }
        for x in 0..output[0] {
            if let Some((sx, sy)) = map(x, y).filter(|(sx, sy)| *sx < width && *sy < height) {
                let chunk = (sy / 512 * across + sx / 512) as usize;
                let local = (sy % 512) * 512 + sx % 512;
                let dest = y as u64 * output[0] as u64 + x as u64;
                if positions[chunk] >= offsets[chunk + 1] {
                    return Err("inconsistent pixel mapping".into());
                }
                samples[positions[chunk]] = (dest << 18) | local as u64;
                positions[chunk] += 1;
            }
        }
    }
    if positions.iter().zip(&offsets[1..]).any(|(a, b)| a != b) {
        return Err("inconsistent pixel mapping".into());
    }
    let mut result = vec![0; count];
    for (index, range) in offsets.windows(2).enumerate() {
        let bucket = &samples[range[0]..range[1]];
        if bucket.is_empty() {
            continue;
        }
        if canceled() {
            return Err("categorical acquisition canceled".into());
        }
        let (actual_w, actual_h) = decoder.chunk_data_dimensions(index as u32);
        let pixels = match decoder
            .read_chunk(index as u32)
            .map_err(|e| e.to_string())?
        {
            DecodingResult::U8(values) => values,
            _ => return Err("unexpected TIFF sample type".into()),
        };
        if pixels.len() != actual_w as usize * actual_h as usize {
            return Err("invalid TIFF chunk".into());
        }
        for &packed in bucket {
            let local = (packed & ((1 << 18) - 1)) as usize;
            let x = local % 512;
            let y = local / 512;
            if x >= actual_w as usize || y >= actual_h as usize {
                return Err("invalid source pixel".into());
            }
            result[(packed >> 18) as usize] = pixels[y * actual_w as usize + x];
        }
    }
    Ok(result)
}

pub(crate) fn read_u8_window<R: Read + Seek>(
    reader: R,
    window: U8Window,
    canceled: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    let reader = PaletteIndices::new(reader)?;
    let mut decoder = Decoder::new(reader).map_err(|e| e.to_string())?;
    let (width, height) = decoder.dimensions().map_err(|e| e.to_string())?;
    if [width, height] != window.source_size {
        return Err("TIFF dimensions do not match the expected product".into());
    }
    if decoder.colortype().map_err(|e| e.to_string())? != tiff::ColorType::Gray(8)
        || decoder.get_chunk_type() != ChunkType::Tile
    {
        return Err("expected a tiled, single-channel unsigned 8-bit TIFF".into());
    }
    let scale = decoder
        .get_tag_f64_vec(Tag::ModelPixelScaleTag)
        .map_err(|e| e.to_string())?;
    let tie = decoder
        .get_tag_f64_vec(Tag::ModelTiepointTag)
        .map_err(|e| e.to_string())?;
    let keys = decoder
        .get_tag_u16_vec(Tag::GeoKeyDirectoryTag)
        .map_err(|e| e.to_string())?;
    if !keys
        .get(4..)
        .unwrap_or_default()
        .as_chunks::<4>()
        .0
        .contains(&[2048, 0, 1, 4326])
    {
        return Err("expected geographic WGS84 coordinates".into());
    }
    if !keys
        .get(4..)
        .unwrap_or_default()
        .as_chunks::<4>()
        .0
        .contains(&[1025, 0, 1, 1])
    {
        return Err("expected pixel-area registration".into());
    }
    if scale.len() < 2
        || tie.len() < 6
        || scale[0] <= 0.0
        || scale[1] <= 0.0
        || tie[..3] != [0.0, 0.0, 0.0]
    {
        return Err("invalid TIFF georeferencing".into());
    }
    let actual = [
        tie[3],
        tie[4] - scale[1] * height as f64,
        tie[3] + scale[0] * width as f64,
        tie[4],
    ];
    if actual
        .iter()
        .zip(window.bounds)
        .any(|(a, b)| !a.is_finite() || !b.is_finite() || (a - b).abs() > 1e-6)
    {
        return Err("TIFF bounds do not match the requested source tile".into());
    }
    let [x0, y0, x1, y1] = window.pixels;
    let [out_w, out_h] = window.output;
    let count = (out_w as usize)
        .checked_mul(out_h as usize)
        .filter(|v| *v > 0 && *v <= 16_000_000)
        .ok_or("output raster exceeds the pixel limit")?;
    if x0 >= x1 || y0 >= y1 || x1 > width || y1 > height {
        return Err("invalid TIFF window".into());
    }
    let (cw, ch) = decoder.chunk_dimensions();
    if cw == 0 || ch == 0 || (cw as u64) * (ch as u64) > 16_000_000 {
        return Err("TIFF chunk exceeds the pixel limit".into());
    }
    let across = width.div_ceil(cw);
    let mut output = vec![0u8; count];
    let source_x =
        |x: u32| x0 + (((2 * x as u64 + 1) * (x1 - x0) as u64) / (2 * out_w as u64)) as u32;
    let source_y =
        |y: u32| y0 + (((2 * y as u64 + 1) * (y1 - y0) as u64) / (2 * out_h as u64)) as u32;
    let lower_bound = |length: u32, target: u32, sample: &dyn Fn(u32) -> u32| {
        let (mut low, mut high) = (0, length);
        while low < high {
            let middle = low + (high - low) / 2;
            if sample(middle) < target {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    };
    for cy in y0 / ch..=(y1 - 1) / ch {
        for cx in x0 / cw..=(x1 - 1) / cw {
            if canceled() {
                return Err("categorical acquisition canceled".into());
            }
            let index = cy
                .checked_mul(across)
                .and_then(|i| i.checked_add(cx))
                .ok_or("TIFF chunk index overflow")?;
            let (actual_w, actual_h) = decoder.chunk_data_dimensions(index);
            let first_y = lower_bound(out_h, cy * ch, &source_y);
            let end_y = lower_bound(out_h, cy * ch + actual_h, &source_y);
            let first_x = lower_bound(out_w, cx * cw, &source_x);
            let end_x = lower_bound(out_w, cx * cw + actual_w, &source_x);
            if first_x == end_x || first_y == end_y {
                continue;
            }
            let chunk = match decoder.read_chunk(index).map_err(|e| e.to_string())? {
                DecodingResult::U8(values) => values,
                _ => return Err("unexpected TIFF sample type".into()),
            };
            if chunk.len() != actual_w as usize * actual_h as usize {
                return Err("invalid TIFF chunk length".into());
            }
            for y in first_y..end_y {
                let sy = source_y(y);
                for x in first_x..end_x {
                    let sx = source_x(x);
                    output[y as usize * out_w as usize + x as usize] = chunk
                        [(sy - cy * ch) as usize * actual_w as usize + (sx - cx * cw) as usize];
                }
            }
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    // A small tiled palette TIFF containing 32x32 original class values.
    // Its tags are deliberately generated here so no external data is needed.
    #[test]
    fn palette_directory_bounds_apply_to_streams_and_files() {
        for big in [false, true] {
            for little in [true, false] {
                let mut data = if little {
                    b"II".to_vec()
                } else {
                    b"MM".to_vec()
                };
                let mut add = |n: u64, len: usize| {
                    if little {
                        data.extend(&n.to_le_bytes()[..len])
                    } else {
                        data.extend(&n.to_be_bytes()[8 - len..])
                    }
                };
                if big {
                    add(43, 2);
                    add(8, 2);
                    add(0, 2);
                    add(16, 8);
                    add(1, 8);
                } else {
                    add(42, 2);
                    add(8, 4);
                    add(1, 2);
                }
                add(262, 2);
                add(3, 2);
                let width = if big { 8 } else { 4 };
                add(1, width);
                add(3, 2);
                add(0, width - 2);
                for len in 0..data.len() {
                    assert!(grayscale_indices(data[..len].to_vec()).is_err());
                }
                let expected = grayscale_indices(data.clone()).unwrap();
                assert_ne!(expected, data);
                let mut stream = PaletteIndices::new(Cursor::new(&data)).unwrap();
                let mut out = Vec::new();
                stream.read_to_end(&mut out).unwrap();
                assert_eq!(out, expected);
                let start = if big { 16 } else { 8 };
                for range in [start - width..start, start..start + if big { 8 } else { 2 }] {
                    let mut bad = data.clone();
                    bad[range].fill(255);
                    assert!(grayscale_indices(bad).is_err());
                }
            }
        }
    }

    fn fixture() -> Vec<u8> {
        let count = 14u16;
        let mut bytes = vec![0u8; 8 + 2 + count as usize * 12 + 4];
        bytes[0..4].copy_from_slice(&[b'I', b'I', 42, 0]);
        bytes[4..8].copy_from_slice(&8u32.to_le_bytes());
        bytes[8..10].copy_from_slice(&count.to_le_bytes());
        let mut entries = Vec::<(u16, u16, u32, u32)>::new();
        let mut extra = |data: &[u8]| {
            let pos = bytes.len() as u32;
            bytes.extend_from_slice(data);
            pos
        };
        let mut offsets = Vec::new();
        for cy in 0..2u32 {
            for cx in 0..2u32 {
                let mut tile = Vec::new();
                for y in 0..16u32 {
                    for x in 0..16u32 {
                        tile.push(((cy * 16 + y) * 32 + cx * 16 + x) as u8);
                    }
                }
                offsets.push(extra(&tile));
            }
        }
        let offsets = extra(
            &offsets
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        let sizes = extra(
            &[256u32, 256, 256, 256]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        let scale = extra(
            &[1.0f64, 1.0, 0.0]
                .into_iter()
                .flat_map(f64::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        let tie = extra(
            &[0.0f64, 0.0, 0.0, 0.0, 32.0, 0.0]
                .into_iter()
                .flat_map(f64::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        let keys = extra(
            &[1u16, 1, 0, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326]
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        entries.extend([
            (256, 4, 1, 32),
            (257, 4, 1, 32),
            (258, 3, 1, 8),
            (259, 3, 1, 1),
            (262, 3, 1, 3),
            (277, 3, 1, 1),
            (284, 3, 1, 1),
            (322, 4, 1, 16),
            (323, 4, 1, 16),
            (324, 4, 4, offsets),
            (325, 4, 4, sizes),
            (33550, 12, 3, scale),
            (33922, 12, 6, tie),
            (34735, 3, 12, keys),
        ]);
        for (i, (tag, kind, n, value)) in entries.into_iter().enumerate() {
            let at = 10 + i * 12;
            bytes[at..at + 2].copy_from_slice(&tag.to_le_bytes());
            bytes[at + 2..at + 4].copy_from_slice(&kind.to_le_bytes());
            bytes[at + 4..at + 8].copy_from_slice(&n.to_le_bytes());
            bytes[at + 8..at + 12].copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    fn window() -> U8Window {
        U8Window {
            bounds: [0.0, 0.0, 32.0, 32.0],
            source_size: [32, 32],
            pixels: [8, 8, 24, 24],
            output: [8, 8],
        }
    }

    #[test]
    fn reads_only_the_requested_palette_indices_with_nearest_sampling() {
        let pixels = read_u8_window(Cursor::new(fixture()), window(), &|| false).unwrap();
        assert_eq!(pixels.len(), 64);
        for y in 0..8usize {
            for x in 0..8usize {
                let original_x = 9 + x * 2;
                let original_y = 9 + y * 2;
                assert_eq!(pixels[y * 8 + x], (original_y * 32 + original_x) as u8);
            }
        }
    }

    #[test]
    fn refuses_wrong_geography_and_cancellation() {
        let mut bad = window();
        bad.bounds[0] = 1.0;
        assert!(read_u8_window(Cursor::new(fixture()), bad, &|| false).is_err());
        assert!(read_u8_window(Cursor::new(fixture()), window(), &|| true).is_err());
    }
}
