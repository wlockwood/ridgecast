//! Scratch-only storage evidence. Reopening never implies a cold disk read.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::Path;
use std::time::Instant;

/// Actual filesystem volume identity, queried only on workers. Unsupported
/// platforms and inaccessible volumes remain session-only, never path-scoped.
pub fn storage_identity(path: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        windows_volume_identity(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}
#[cfg(windows)]
fn windows_volume_identity(path: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetVolumePathNameW(file_name: *const u16, volume_path: *mut u16, length: u32) -> i32;
        fn GetVolumeNameForVolumeMountPointW(
            mount_point: *const u16,
            volume_name: *mut u16,
            length: u32,
        ) -> i32;
        fn GetVolumeInformationW(
            root: *const u16,
            volume_name: *mut u16,
            volume_name_size: u32,
            serial: *mut u32,
            maximum_component_length: *mut u32,
            flags: *mut u32,
            filesystem_name: *mut u16,
            filesystem_name_size: u32,
        ) -> i32;
    }
    let path = path.canonicalize().ok()?;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.len() > 32766 || wide.contains(&0) {
        return None;
    }
    wide.push(0);
    let mut mount = vec![0u16; 32768];
    let mut volume = [0u16; 64];
    let mut serial = 0u32;
    // SAFETY: all input strings are terminated UTF-16; output buffers are
    // writable and sized by the corresponding lengths. Optional unused output
    // buffers are null with zero size, as required by the Windows API.
    let succeeded = unsafe {
        GetVolumePathNameW(wide.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) != 0
            && GetVolumeNameForVolumeMountPointW(
                mount.as_ptr(),
                volume.as_mut_ptr(),
                volume.len() as u32,
            ) != 0
            && GetVolumeInformationW(
                mount.as_ptr(),
                std::ptr::null_mut(),
                0,
                &mut serial,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            ) != 0
    };
    if !succeeded {
        return None;
    }
    let end = volume.iter().position(|&unit| unit == 0)?;
    Some(format!(
        "windows-volume:{}:{serial:08x}",
        String::from_utf16(&volume[..end]).ok()?
    ))
}

/// `Unknown` is the first read after writing, which may or may not hit the OS cache; the
/// cache is never flushed, so no read is ever labeled cold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheState {
    Warm,
    Unknown,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StorageRead {
    pub bytes: u64,
    pub files: usize,
    pub seconds: f64,
    pub cache_state: CacheState,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompressionDiagnostic {
    pub level: i32,
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub seconds: f64,
    pub envelope_verified: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StorageEvidence {
    pub memory_read_seconds: f64,
    pub write_seconds: f64,
    pub write_bytes: u64,
    pub synced: bool,
    pub reads: Vec<StorageRead>,
    pub compression: Vec<CompressionDiagnostic>,
}
impl StorageEvidence {
    /// Bounds-checks evidence from the editable calibration file (sizes, counts, known zstd levels).
    pub(super) fn valid(&self) -> bool {
        super::positive(self.memory_read_seconds)
            && super::positive(self.write_seconds)
            && self.write_bytes <= 256 * 1024 * 1024
            && self.reads.len() <= 8
            && self.reads.iter().all(|r| {
                super::positive(r.seconds) && r.files <= 128 && r.bytes <= 256 * 1024 * 1024
            })
            && self.compression.len() <= 2
            && self.compression.iter().all(|c| {
                matches!(c.level, 3 | 9)
                    && super::positive(c.seconds)
                    && c.envelope_verified
                    && c.input_bytes <= 256 * 1024 * 1024
                    && c.output_bytes <= 256 * 1024 * 1024
            })
    }
}
/// Creates a throwaway directory inside the LiDAR cache so the benchmark measures the same
/// volume production will use.
pub(super) fn scratch(cache: &Path) -> Result<tempfile::TempDir, String> {
    // The temporary-directory owner only removes the directory it created.
    // A failed or canceled benchmark cannot touch a production cache entry.
    std::fs::create_dir_all(cache)
        .map_err(|e| format!("Cannot prepare LiDAR benchmark cache volume: {e}"))?;
    tempfile::Builder::new()
        .prefix("ridgecast-lidar-benchmark-")
        .tempdir_in(cache)
        .map_err(|e| e.to_string())
}
/// Times a ~4 MiB elevation-plus-support payload: memory copy, buffered write, two large reads,
/// 64 small reads, and zstd levels 3 and 9 (byte-shuffled, round-tripped through the production
/// decoder). Worker-only; deletes its files before returning.
pub(super) fn measure(
    directory: &Path,
    cancel: &dyn Fn() -> bool,
) -> Result<StorageEvidence, String> {
    let mut input = Vec::with_capacity(4 * 1024 * 1024);
    for index in 0..512 * 1024 {
        input.extend_from_slice(&(100.0f32 + (index % 4096) as f32 * 0.003).to_le_bytes());
    }
    // Include provenance cells as well as elevation samples in the diagnostic
    // payload, using the production sidecar's stable byte representation.
    for index in 0..256 * 1024 {
        let mut support = crate::engine::lidar::geometry::CellSupport::default();
        if index % 8 != 0 {
            support.observe_surface();
            support.observe_ground(index % 3 != 0);
        }
        input.extend_from_slice(&support.to_bytes());
    }
    let started = Instant::now();
    let memory_copy = input.clone();
    std::hint::black_box(&memory_copy);
    let memory_read_seconds = started.elapsed().as_secs_f64();
    drop(memory_copy);
    let expected = Sha256::digest(&input);
    if cancel() {
        return Err("LiDAR benchmark canceled.".into());
    }
    let large = directory.join("storage-large.bin");
    let started = Instant::now();
    let mut file = std::fs::File::create(&large).map_err(|e| e.to_string())?;
    file.write_all(&input).map_err(|e| e.to_string())?;
    // Matches the production rename writer's buffered semantics, without
    // claiming power-loss durability or flushing the filesystem's read cache.
    file.flush().map_err(|e| e.to_string())?;
    drop(file);
    let write_seconds = started.elapsed().as_secs_f64();
    let mut reads = Vec::new();
    for state in [CacheState::Unknown, CacheState::Warm] {
        if cancel() {
            return Err("LiDAR benchmark canceled.".into());
        }
        let started = Instant::now();
        let mut bytes = Vec::with_capacity(input.len());
        std::fs::File::open(&large)
            .map_err(|e| e.to_string())?
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        let seconds = started.elapsed().as_secs_f64();
        if Sha256::digest(&bytes) != expected {
            return Err("Storage benchmark readback failed.".into());
        }
        reads.push(StorageRead {
            bytes: bytes.len() as u64,
            files: 1,
            seconds,
            cache_state: state,
        });
    }
    let small_dir = directory.join("small-files");
    std::fs::create_dir(&small_dir).map_err(|e| e.to_string())?;
    for index in 0..64 {
        if cancel() {
            return Err("LiDAR benchmark canceled.".into());
        }
        std::fs::write(small_dir.join(format!("{index}.bin")), &input[..8192])
            .map_err(|e| e.to_string())?;
    }
    let started = Instant::now();
    for index in 0..64 {
        if cancel() {
            return Err("LiDAR benchmark canceled.".into());
        }
        let bytes =
            std::fs::read(small_dir.join(format!("{index}.bin"))).map_err(|e| e.to_string())?;
        if bytes != input[..8192] {
            return Err("Small-file storage readback failed.".into());
        }
    }
    reads.push(StorageRead {
        bytes: 64 * 8192,
        files: 64,
        seconds: started.elapsed().as_secs_f64(),
        cache_state: CacheState::Unknown,
    });
    let mut shuffled = Vec::with_capacity(input.len());
    for lane in 0..4 {
        for word in input.as_chunks::<4>().0 {
            shuffled.push(word[lane]);
        }
    }
    let mut compression = Vec::new();
    for level in [3, 9] {
        if cancel() {
            return Err("LiDAR benchmark canceled.".into());
        }
        let started = Instant::now();
        let packed =
            zstd::stream::encode_all(shuffled.as_slice(), level).map_err(|e| e.to_string())?;
        let seconds = started.elapsed().as_secs_f64();
        let output_bytes = packed.len() as u64;
        let restored =
            crate::engine::terrain::blob::decompress(packed).map_err(|e| e.to_string())?;
        if restored != input {
            return Err("Compression diagnostic did not preserve the production envelope.".into());
        }
        compression.push(CompressionDiagnostic {
            level,
            input_bytes: input.len() as u64,
            output_bytes,
            seconds,
            envelope_verified: true,
        });
    }
    // Avoid counting the diagnostic payload against subsequent artifact caps.
    std::fs::remove_file(large).map_err(|e| e.to_string())?;
    std::fs::remove_dir_all(small_dir).map_err(|e| e.to_string())?;
    Ok(StorageEvidence {
        memory_read_seconds,
        write_seconds,
        write_bytes: input.len() as u64,
        synced: false,
        reads,
        compression,
    })
}
