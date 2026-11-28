//! Preflight 7z metadata before the decoder allocates dictionaries or expands
//! encoded headers. Source tests accept the normal COPY/LZMA/LZMA2 archives.

use super::{MAX_EXTRACT_BYTES, check_cancel};
use sevenz_rust2::{Archive, ArchiveReader, Password};
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

const MAX_HEADER_BYTES: u64 = 64 * 1024;
const MAX_DICTIONARY_BYTES: u64 = 64 * 1024 * 1024;
const SIGNATURE: &[u8; 6] = b"7z\xbc\xaf\x27\x1c";

/// A file whose reads and seeks fail once the test is canceled or past its deadline, so a
/// slow decode of a local archive still honors the same limits as the network.
pub(super) struct CheckedFile<'a> {
    file: std::fs::File,
    cancel: &'a AtomicBool,
    deadline: Instant,
}

impl Read for CheckedFile<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        check_cancel(self.cancel, self.deadline).map_err(std::io::Error::other)?;
        self.file.read(buffer)
    }
}

impl Seek for CheckedFile<'_> {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        check_cancel(self.cancel, self.deadline).map_err(std::io::Error::other)?;
        self.file.seek(position)
    }
}

fn crc(bytes: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(bytes);
    crc.sum()
}

/// Let sevenz parse encoded-header stream descriptors as plain metadata. The
/// synthetic header uses MainStreamsInfo, so this step never decompresses data.
fn metadata_archive(header: &[u8]) -> Result<Archive, String> {
    // Builds a 32-byte 7z start header (signature, version 0.4, start-header CRC, next-header
    // offset 0, size, CRC) followed directly by `header`, so the parser sees a valid archive.
    let mut bytes = vec![0; 32];
    bytes[..6].copy_from_slice(SIGNATURE);
    bytes[7] = 4;
    bytes[20..28].copy_from_slice(&(header.len() as u64).to_le_bytes());
    bytes[28..32].copy_from_slice(&crc(header).to_le_bytes());
    let start_crc = crc(&bytes[12..32]);
    bytes[8..12].copy_from_slice(&start_crc.to_le_bytes());
    bytes.extend_from_slice(header);
    Archive::read(&mut Cursor::new(bytes), &Password::empty()).map_err(|error| error.to_string())
}

/// Rejects archives whose declared sizes or coders could blow up memory or time: total
/// unpacked size over `unpack_limit`, more than 8 coders per block, cyclic or incomplete coder
/// chains, unsupported methods, or combined dictionaries over `MAX_DICTIONARY_BYTES`. Reads
/// declared metadata only; nothing is decompressed.
fn check_blocks(archive: &Archive, unpack_limit: u64) -> Result<(), String> {
    let mut unpack_total = 0u64;
    for block in &archive.blocks {
        unpack_total = unpack_total
            .checked_add(block.get_unpack_size())
            .ok_or("Archive size overflow")?;
        if unpack_total > unpack_limit || block.coders.len() > 8 {
            return Err("Archive exceeds the source test header/extraction limits".into());
        }
        let mut visited = Vec::with_capacity(block.coders.len());
        for (index, _) in block.ordered_coder_iter() {
            if visited.contains(&index) {
                return Err("Cyclic archive compression chain".into());
            }
            visited.push(index);
        }
        if visited.len() != block.coders.len() {
            return Err("Incomplete archive compression chain".into());
        }
        let mut dictionaries = 0u64;
        for (index, coder) in block.coders.iter().enumerate() {
            if block.get_unpack_size_at_index(index) > unpack_limit {
                return Err("Archive intermediate output exceeds the source test limit".into());
            }
            let props = coder.properties();
            // Dictionary size by method id: 0x00 COPY (none), 0x030101 LZMA (u32 in props
            // bytes 1..5), 0x21 LZMA2 (one prop byte encodes it as (2 | bit0) << (bits/2 + 11)).
            let dictionary = match coder.encoder_method_id() {
                [0x00] => 0,
                [0x03, 0x01, 0x01] if props.len() == 5 => u32::from_le_bytes(
                    props[1..5]
                        .try_into()
                        .map_err(|_| "Invalid LZMA properties")?,
                ) as u64,
                [0x21] if props.len() == 1 && props[0] < 40 => {
                    let bits = u32::from(props[0]);
                    u64::from(2 | (bits & 1)) << (bits / 2 + 11)
                }
                _ => return Err(
                    "Source tests require COPY, LZMA, or LZMA2 archives with bounded dictionaries"
                        .into(),
                ),
            };
            dictionaries = dictionaries
                .checked_add(dictionary)
                .ok_or("Archive dictionary overflow")?;
            if dictionaries > MAX_DICTIONARY_BYTES {
                return Err("Archive dictionaries exceed the 64 MiB source test limit".into());
            }
        }
    }
    Ok(())
}

/// Validates the 7z start header, the (possibly encoded) header, and every block's coders
/// before returning a reader, so opening never allocates attacker-chosen amounts. The
/// returned reader decodes on one thread so `copy_bounded` limits apply to its output.
pub(super) fn open<'a>(
    path: &Path,
    cancel: &'a AtomicBool,
    deadline: Instant,
) -> Result<ArchiveReader<CheckedFile<'a>>, String> {
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let length = file.metadata().map_err(|error| error.to_string())?.len();
    let mut file = CheckedFile {
        file,
        cancel,
        deadline,
    };
    let mut signature = [0u8; 32];
    file.read_exact(&mut signature)
        .map_err(|error| error.to_string())?;
    if &signature[..6] != SIGNATURE
        || crc(&signature[12..])
            != u32::from_le_bytes(
                signature[8..12]
                    .try_into()
                    .map_err(|_| "Invalid 7z signature")?,
            )
    {
        return Err("Invalid 7z signature or start-header checksum".into());
    }
    let offset = u64::from_le_bytes(
        signature[12..20]
            .try_into()
            .map_err(|_| "Invalid 7z offset")?,
    );
    let size = u64::from_le_bytes(
        signature[20..28]
            .try_into()
            .map_err(|_| "Invalid 7z header size")?,
    );
    let position = 32u64
        .checked_add(offset)
        .ok_or("7z header offset overflow")?;
    if size == 0
        || size > MAX_HEADER_BYTES
        || position.checked_add(size).is_none_or(|end| end > length)
    {
        return Err(
            "7z header exceeds the source test's 64 KiB limit or lies outside the file".into(),
        );
    }
    file.seek(SeekFrom::Start(position))
        .map_err(|error| error.to_string())?;
    let mut header = vec![0; size as usize];
    file.read_exact(&mut header)
        .map_err(|error| error.to_string())?;
    if crc(&header)
        != u32::from_le_bytes(
            signature[28..32]
                .try_into()
                .map_err(|_| "Invalid 7z checksum")?,
        )
    {
        return Err("Invalid 7z header checksum".into());
    }
    if header[0] == 0x17 {
        let mut plain = vec![0x01, 0x04]; // Header, MainStreamsInfo
        plain.extend_from_slice(&header[1..]);
        plain.push(0); // End of Header
        let metadata = metadata_archive(&plain)?;
        if metadata.blocks.len() != 1 {
            return Err("Source tests require a single encoded-header block".into());
        }
        check_blocks(&metadata, MAX_HEADER_BYTES)?;
    } else if header[0] != 0x01 {
        return Err("Unsupported 7z header".into());
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|error| error.to_string())?;
    let mut reader =
        ArchiveReader::new(file, Password::empty()).map_err(|error| error.to_string())?;
    check_blocks(reader.archive(), MAX_EXTRACT_BYTES)?;
    // The multithreaded LZMA2 reader buffers each work unit before callbacks
    // receive it. Single-thread decoding keeps output subject to copy_bounded.
    reader.set_thread_count(1);
    Ok(reader)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_archive_passes_preflight_and_decodes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sample.7z");
        let mut writer = sevenz_rust2::ArchiveWriter::create(&path).unwrap();
        writer
            .push_archive_entry(
                sevenz_rust2::ArchiveEntry::new_file("sample.tif"),
                Some(Cursor::new(b"raster")),
            )
            .unwrap();
        writer.finish().unwrap();
        let cancel = AtomicBool::new(false);
        let mut reader = open(
            &path,
            &cancel,
            Instant::now() + std::time::Duration::from_secs(90),
        )
        .unwrap();
        let mut data = Vec::new();
        reader
            .for_each_entries(|_, input| {
                input.read_to_end(&mut data)?;
                Ok(true)
            })
            .unwrap();
        assert_eq!(data, b"raster");
    }

    #[test]
    fn oversized_header_is_rejected_before_allocation() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("hostile.7z");
        let mut signature = [0u8; 32];
        signature[..6].copy_from_slice(SIGNATURE);
        signature[20..28].copy_from_slice(&(MAX_HEADER_BYTES + 1).to_le_bytes());
        let checksum = crc(&signature[12..]);
        signature[8..12].copy_from_slice(&checksum.to_le_bytes());
        std::fs::write(&path, signature).unwrap();
        let cancel = AtomicBool::new(false);
        assert!(
            open(
                &path,
                &cancel,
                Instant::now() + std::time::Duration::from_secs(90)
            )
            .err()
            .unwrap()
            .contains("64 KiB")
        );
    }

    #[test]
    fn encoded_header_expansion_and_dictionary_are_checked_before_decode() {
        for (dictionary, unpack, expected) in [
            (40, vec![1u8], "bounded dictionaries"),
            (16, vec![0xc1u8, 1, 0], "header/extraction limits"), // 65,537 bytes
        ] {
            // EncodedHeader, PackInfo (one byte), UnpackInfo (one LZMA2
            // coder), CodersUnpackSize. No compressed bytes are supplied:
            // reaching decompression would yield a different error.
            let mut header = vec![
                0x17, 6, 0, 1, 9, 1, 0, 7, 11, 1, 0, 1, 0x21, 0x21, 1, dictionary, 12,
            ];
            header.extend(unpack);
            header.extend([0, 0]);
            let mut bytes = vec![0u8; 32];
            bytes[..6].copy_from_slice(SIGNATURE);
            bytes[7] = 4;
            bytes[20..28].copy_from_slice(&(header.len() as u64).to_le_bytes());
            bytes[28..32].copy_from_slice(&crc(&header).to_le_bytes());
            let checksum = crc(&bytes[12..]);
            bytes[8..12].copy_from_slice(&checksum.to_le_bytes());
            bytes.extend(header);
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("hostile.7z");
            std::fs::write(&path, bytes).unwrap();
            let cancel = AtomicBool::new(false);
            let error = open(
                &path,
                &cancel,
                Instant::now() + std::time::Duration::from_secs(90),
            )
            .err()
            .unwrap();
            assert!(error.contains(expected), "{error}");
        }
    }
}
