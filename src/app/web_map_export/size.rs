use std::io::{self, Write};

pub(crate) const MAX_HTML_BYTES: u64 = 24 * 1024 * 1024;

pub(super) fn base64_bytes(bytes: u64) -> u64 {
    bytes.div_ceil(3).saturating_mul(4)
}

pub(super) fn profile_samples(distance_m: f64) -> u64 {
    ((distance_m / 30.0).ceil() as u64).clamp(10, 600)
}

/// Embedded JSON provides a baseline. Profile lengths vary with the sampled
/// terrain and the number of directional budgets that can be prepared.
pub(super) fn estimate_html_size(
    fixed: u64,
    json_bytes: u64,
    samples: u64,
    pairs: u64,
) -> (u64, u64) {
    let base = fixed.saturating_add(json_bytes);
    let low = base
        .saturating_add(pairs.saturating_mul(300))
        .saturating_add(samples.saturating_mul(35));
    let high = base
        .saturating_add(pairs.saturating_mul(800))
        .saturating_add(samples.saturating_mul(85));
    (low, high)
}

pub(super) struct ByteLimit<W> {
    inner: W,
    limit: u64,
    pub bytes: u64,
    pub exceeded: bool,
}

impl<W> ByteLimit<W> {
    pub(super) fn new(inner: W, limit: u64) -> Self {
        Self {
            inner,
            limit,
            bytes: 0,
            exceeded: false,
        }
    }
}

impl<W: Write> Write for ByteLimit<W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if self.bytes.saturating_add(buffer.len() as u64) > self.limit {
            self.exceeded = true;
            return Err(io::Error::other("Interactive map size limit exceeded."));
        }
        let written = self.inner.write(buffer)?;
        self.bytes += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_map_size_accounts_for_base64_padding_and_profile_distance() {
        assert_eq!(base64_bytes(0), 0);
        assert_eq!(base64_bytes(1), 4);
        assert_eq!(base64_bytes(3), 4);
        assert_eq!(base64_bytes(4), 8);
        assert_eq!(profile_samples(10.0), 10);
        assert_eq!(profile_samples(900.0), 30);
        assert_eq!(profile_samples(90_000.0), 600);
        assert_eq!(estimate_html_size(100, 20, 0, 0), (120, 120));
        assert_eq!(estimate_html_size(100, 20, 10, 1), (770, 1_770));
    }

    #[test]
    fn web_map_size_writer_rejects_overflow_without_writing_partial_field() {
        let mut writer = ByteLimit::new(Vec::new(), 4);
        writer.write_all(b"abc").unwrap();
        assert!(writer.write_all(b"de").is_err());
        assert!(writer.exceeded);
        writer.write_all(b"d").unwrap();
        assert_eq!(writer.bytes, 4);
        assert_eq!(writer.inner, b"abcd");
    }
}
