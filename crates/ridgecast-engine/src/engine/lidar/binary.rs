//! Shared fixed-width reads for point records, spatial indexes and ZIP metadata.
use super::{SurfaceError, SurfaceErrorCode, SurfaceResult};

fn field<const N: usize>(bytes: &[u8], offset: usize) -> SurfaceResult<[u8; N]> {
    bytes
        .get(offset..)
        .and_then(<[u8]>::first_chunk)
        .copied()
        .ok_or_else(|| {
            SurfaceError::new(
                SurfaceErrorCode::PdalFailed,
                "truncated LiDAR metadata field",
            )
        })
}
pub(super) fn u16le(bytes: &[u8], offset: usize) -> SurfaceResult<u16> {
    Ok(u16::from_le_bytes(field(bytes, offset)?))
}
pub(super) fn u32le(bytes: &[u8], offset: usize) -> SurfaceResult<u32> {
    Ok(u32::from_le_bytes(field(bytes, offset)?))
}
pub(super) fn i32le(bytes: &[u8], offset: usize) -> SurfaceResult<i32> {
    Ok(i32::from_le_bytes(field(bytes, offset)?))
}
pub(super) fn u64le(bytes: &[u8], offset: usize) -> SurfaceResult<u64> {
    Ok(u64::from_le_bytes(field(bytes, offset)?))
}
pub(super) fn f64le(bytes: &[u8], offset: usize) -> SurfaceResult<f64> {
    Ok(f64::from_le_bytes(field(bytes, offset)?))
}
pub(super) fn u32be(bytes: &[u8], offset: usize) -> SurfaceResult<u32> {
    Ok(u32::from_be_bytes(field(bytes, offset)?))
}
