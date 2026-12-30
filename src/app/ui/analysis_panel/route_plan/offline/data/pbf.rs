//! Validate framing and bound decompression before routx sees a PBF block.
use std::io::{self, Cursor, Read};

use flate2::read::ZlibDecoder;
use prost::Message;

use super::{CancellationToken, MAX_EXTRACT_BYTES, check_io};

const MAX_HEADER: usize = 64 * 1024;
const MAX_BLOB: usize = 32 * 1024 * 1024;
const MAX_DECODED: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Message)]
struct Header {
    #[prost(string, required, tag = "1")]
    kind: String,
    #[prost(int32, required, tag = "3")]
    size: i32,
}

#[derive(Message)]
struct Blob {
    #[prost(int32, optional, tag = "2")]
    raw_size: Option<i32>,
    #[prost(oneof = "Payload", tags = "1, 3, 4, 5, 6, 7")]
    data: Option<Payload>,
}

#[derive(prost::Oneof)]
enum Payload {
    #[prost(bytes, tag = "1")]
    Raw(Vec<u8>),
    #[prost(bytes, tag = "3")]
    Zlib(Vec<u8>),
    #[prost(bytes, tag = "4")]
    Lzma(Vec<u8>),
    #[prost(bytes, tag = "5")]
    Bzip2(Vec<u8>),
    #[prost(bytes, tag = "6")]
    Lz4(Vec<u8>),
    #[prost(bytes, tag = "7")]
    Zstd(Vec<u8>),
}

pub(super) struct CheckedPbf<'a, R> {
    input: R,
    cancel: &'a CancellationToken,
    block: Cursor<Vec<u8>>,
    encoded_bytes: u64,
    decoded_bytes: u64,
}

impl<'a, R: Read> CheckedPbf<'a, R> {
    pub(super) fn new(input: R, cancel: &'a CancellationToken) -> Self {
        Self {
            input,
            cancel,
            block: Cursor::default(),
            encoded_bytes: 0,
            decoded_bytes: 0,
        }
    }

    fn refill(&mut self) -> io::Result<bool> {
        let mut prefix = [0; 4];
        if self.input.read(&mut prefix[..1])? == 0 {
            return Ok(false);
        }
        self.input
            .read_exact(&mut prefix[1..])
            .map_err(truncation)?;
        let header_size = u32::from_be_bytes(prefix) as usize;
        if !(1..MAX_HEADER).contains(&header_size) {
            return Err(invalid("Invalid OSM PBF block header length."));
        }
        let mut bytes = Vec::from(prefix);
        bytes.resize(4 + header_size, 0);
        self.input.read_exact(&mut bytes[4..]).map_err(truncation)?;
        let header = Header::decode(&bytes[4..]).map_err(io::Error::other)?;
        let valid_kind = if self.encoded_bytes == 0 {
            "OSMHeader"
        } else {
            "OSMData"
        };
        if header.kind != valid_kind {
            return Err(invalid("Unexpected OSM PBF block type."));
        }
        let size = usize::try_from(header.size)
            .ok()
            .filter(|size| (1..MAX_BLOB).contains(size))
            .ok_or_else(|| invalid("Invalid OSM PBF block length."))?;
        let header_end = bytes.len();
        self.encoded_bytes += (header_end + size) as u64;
        if self.encoded_bytes > MAX_EXTRACT_BYTES {
            return Err(invalid(super::SIZE_ERROR));
        }
        bytes.resize(header_end + size, 0);
        self.input
            .read_exact(&mut bytes[header_end..])
            .map_err(truncation)?;
        let blob = Blob::decode(&bytes[header_end..]).map_err(io::Error::other)?;
        let decoded = match blob.data {
            Some(Payload::Raw(raw)) if raw.len() < MAX_BLOB => raw.len() as u64,
            Some(Payload::Zlib(zlib)) => {
                let size = blob
                    .raw_size
                    .and_then(|size| u64::try_from(size).ok())
                    .filter(|size| *size < MAX_BLOB as u64)
                    .ok_or_else(|| invalid("Invalid OSM PBF uncompressed block length."))?;
                let mut decoder = ZlibDecoder::new(zlib.as_slice()).take(size + 1);
                let mut count = 0;
                let mut part = [0; 32 * 1024];
                loop {
                    check_io(self.cancel)?;
                    let n = decoder.read(&mut part)?;
                    if n == 0 {
                        break;
                    }
                    count += n as u64;
                }
                if count != size {
                    return Err(invalid("OSM PBF block does not match its declared size."));
                }
                count
            }
            _ => return Err(invalid("Expected raw or zlib-compressed OSM PBF blocks.")),
        };
        self.decoded_bytes += decoded;
        if self.decoded_bytes > MAX_DECODED {
            return Err(invalid(
                "The decoded road extract is too large. Choose a smaller region.",
            ));
        }
        self.block = Cursor::new(bytes);
        Ok(true)
    }
}

impl<R: Read> Read for CheckedPbf<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        check_io(self.cancel)?;
        let n = self.block.read(buf)?;
        if n > 0 || !self.refill()? {
            return Ok(n);
        }
        self.block.read(buf)
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn truncation(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        invalid("Truncated OSM PBF block.")
    } else {
        error
    }
}

#[cfg(test)]
pub(super) fn fixture(data: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    for (kind, data) in [("OSMHeader", &[][..]), ("OSMData", data)] {
        let blob = Blob {
            raw_size: None,
            data: Some(Payload::Raw(data.into())),
        }
        .encode_to_vec();
        let header = Header {
            kind: kind.into(),
            size: blob.len() as i32,
        }
        .encode_to_vec();
        output.extend_from_slice(&(header.len() as u32).to_be_bytes());
        output.extend(header);
        output.extend(blob);
    }
    output
}

#[cfg(test)]
#[test]
fn truncated_or_oversized_frames_are_errors() {
    let cancel = CancellationToken::new();
    for data in [
        vec![0, 0],
        fixture(b"region")[..fixture(b"region").len() - 1].to_vec(),
        u32::MAX.to_be_bytes().to_vec(),
    ] {
        let mut checked = CheckedPbf::new(data.as_slice(), &cancel);
        assert!(checked.read_to_end(&mut Vec::new()).is_err());
    }
    cancel.cancel();
    let mut checked = CheckedPbf::new(&[][..], &cancel);
    assert!(checked.read_to_end(&mut Vec::new()).is_err());
}

#[cfg(test)]
#[test]
fn compressed_blocks_cannot_exceed_their_declared_size() {
    use std::io::Write as _;

    let mut compressed = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    compressed.write_all(&[0; 4096]).unwrap();
    let blob = Blob {
        raw_size: Some(128),
        data: Some(Payload::Zlib(compressed.finish().unwrap())),
    }
    .encode_to_vec();
    let header = Header {
        kind: "OSMHeader".into(),
        size: blob.len() as i32,
    }
    .encode_to_vec();
    let encoded = [&(header.len() as u32).to_be_bytes()[..], &header, &blob].concat();
    let cancel = CancellationToken::new();
    let mut checked = CheckedPbf::new(encoded.as_slice(), &cancel);
    let mut output = Vec::new();
    assert!(checked.read_to_end(&mut output).is_err());
    assert!(output.is_empty());
}
