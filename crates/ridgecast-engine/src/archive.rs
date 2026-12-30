//! Check ZIP allocation claims before the decoder builds its filename index.
//! The caller still caps the bytes actually unpacked from each member.
use std::io::{self, Error, ErrorKind, Read, Seek, SeekFrom};

const MAX_DIRECTORY: u64 = 8 * 1024 * 1024;

fn invalid() -> Error {
    Error::new(ErrorKind::InvalidData, "Invalid or oversized ZIP directory")
}

fn read_at<const N: usize>(bytes: &[u8], at: usize) -> io::Result<[u8; N]> {
    bytes
        .get(at..)
        .and_then(<[u8]>::first_chunk)
        .copied()
        .ok_or_else(invalid)
}

/// Single-disk archives only. Inspect ZIP64 even when classic fields fit,
/// since a ZIP64 locator takes precedence in the underlying decoder.
pub(crate) fn open<R: Read + Seek>(
    mut input: R,
    max_bytes: u64,
    max_members: usize,
) -> io::Result<zip::ZipArchive<R>> {
    let length = input.seek(SeekFrom::End(0))?;
    if length > max_bytes {
        return Err(invalid());
    }
    // The longest possible comment plus end record and optional ZIP64 locator.
    let start = length.saturating_sub(65535 + 22 + 20);
    let mut tail = vec![0; (length - start) as usize];
    input.seek(SeekFrom::Start(start))?;
    input.read_exact(&mut tail)?;
    let pos = tail
        .windows(4)
        .rposition(|w| w == b"PK\x05\x06")
        .ok_or_else(invalid)?;
    let end = &tail[pos..];
    if 22 + usize::from(u16::from_le_bytes(read_at(end, 20)?)) != end.len()
        || end[4..8] != [0; 4]
        || end[8..10] != end[10..12]
    {
        return Err(invalid());
    }
    let (members, bytes, offset, limit) =
        if pos >= 20 && tail[pos - 20..pos].starts_with(b"PK\x06\x07") {
            let locator = &tail[pos - 20..pos];
            let record_at = u64::from_le_bytes(read_at(locator, 8)?);
            if locator[4..8] != [0; 4]
                || locator[16..] != 1u32.to_le_bytes()
                || record_at.checked_add(56) != Some(start + pos as u64 - 20)
            {
                return Err(invalid());
            }
            input.seek(SeekFrom::Start(record_at))?;
            let mut record = [0u8; 56];
            input.read_exact(&mut record)?;
            if !record.starts_with(b"PK\x06\x06")
                || u64::from_le_bytes(read_at(&record, 4)?) != 44
                || record[16..24] != [0; 8]
                || record[24..32] != record[32..40]
            {
                return Err(invalid());
            }
            (
                u64::from_le_bytes(read_at(&record, 32)?),
                u64::from_le_bytes(read_at(&record, 40)?),
                u64::from_le_bytes(read_at(&record, 48)?),
                record_at,
            )
        } else {
            (
                u64::from(u16::from_le_bytes(read_at(end, 10)?)),
                u64::from(u32::from_le_bytes(read_at(end, 12)?)),
                u64::from(u32::from_le_bytes(read_at(end, 16)?)),
                start + pos as u64,
            )
        };
    if members == 0
        || members > max_members as u64
        || bytes > MAX_DIRECTORY
        || members > bytes / 46
        || offset.checked_add(bytes) != Some(limit)
    {
        return Err(invalid());
    }
    input.rewind()?;
    let mut zip = zip::ZipArchive::new(input)?;
    // A duplicate filename can collapse to one entry in the decoder's index.
    if zip.len() as u64 != members || zip.has_overlapping_files()? {
        return Err(invalid());
    }
    Ok(zip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    #[test]
    fn zip_limits_cover_truncation_duplicate_names_and_spoofed_directories() {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for name in ["A.txt", "B.txt"] {
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"sample").unwrap();
        }
        let bytes = writer.finish().unwrap().into_inner();
        let accepts = |bytes: &[u8]| open(Cursor::new(bytes), 4096, 2).is_ok();
        assert!(accepts(&bytes));
        for end in 0..bytes.len() {
            assert!(!accepts(&bytes[..end]));
        }
        assert!(open(Cursor::new(&bytes), 4096, 1).is_err());
        assert!(open(Cursor::new(&bytes), 1, 2).is_err());
        let mut duplicate = bytes.clone();
        for (index, chunk) in bytes.windows(5).enumerate() {
            if chunk == b"B.txt" {
                duplicate[index] = b'A'
            }
        }
        assert!(!accepts(&duplicate));
        let mut bad = bytes;
        let n = bad.len();
        bad[n - 14..n - 10].fill(255);
        assert!(!accepts(&bad));
    }
}
