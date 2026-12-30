//! Read-only Windows probes; called only after a save fails on a worker.
use super::{DiskSpace, Path, io};
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;

// https://learn.microsoft.com/windows/win32/api/tlhelp32/ns-tlhelp32-processentry32w
#[repr(C)]
struct ProcessEntry {
    size: u32,
    usage: u32,
    pid: u32,
    default_heap_id: usize,
    module_id: u32,
    threads: u32,
    parent_pid: u32,
    base_priority: i32,
    flags: u32,
    exe_file: [u16; 260],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDiskFreeSpaceExW(
        directory: *const u16,
        available: *mut u64,
        total: *mut u64,
        free: *mut u64,
    ) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut c_void;
    fn Process32FirstW(snapshot: *mut c_void, entry: *mut ProcessEntry) -> i32;
    fn Process32NextW(snapshot: *mut c_void, entry: *mut ProcessEntry) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
}

pub(super) fn replacement_lock(path: &Path) -> io::Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    // DELETE access is required for rename/replacement. Merely opening this
    // handle does not delete or write the file: no create, truncate, or
    // DELETE_ON_CLOSE flags are used. Share all access and close immediately.
    // https://learn.microsoft.com/windows/win32/api/fileapi/nf-fileapi-createfilew
    match std::fs::OpenOptions::new()
        .access_mode(0x00010000)
        .share_mode(7)
        .open(path)
    {
        Ok(_file) => Ok(false),
        Err(error) if matches!(error.raw_os_error(), Some(32 | 33)) => Ok(true),
        Err(error) => Err(error),
    }
}

pub(super) fn disk_space(path: &Path) -> io::Result<DiskSpace> {
    let mut directory = match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => path.to_path_buf(),
        _ => path.parent().unwrap_or(path).to_path_buf(),
    };
    // Directory creation itself may have failed. Query the nearest existing
    // ancestor and show exactly where the measurement was taken in the report.
    loop {
        match std::fs::metadata(&directory) {
            Ok(metadata) if metadata.is_dir() => break,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if !directory.pop() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no accessible destination directory",
            ));
        }
    }
    let directory = directory.canonicalize()?;
    let mut wide: Vec<u16> = directory.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination contains a null character",
        ));
    }
    // UNC share roots require a trailing separator; it is harmless elsewhere.
    if wide.last() != Some(&(b'\\' as u16)) {
        wide.push(b'\\' as u16);
    }
    wide.push(0);
    let mut available = 0;
    let mut total = 0;
    // SAFETY: input is terminated UTF-16; outputs are writable 64-bit values.
    // The optional total-free output is unused. Available respects user quotas.
    if unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            &mut total,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(DiskSpace {
        checked_at: directory,
        available,
        total,
    })
}

struct Snapshot(*mut c_void);
impl Drop for Snapshot {
    fn drop(&mut self) {
        // SAFETY: this owns a valid snapshot handle and closes it exactly once.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub(super) fn other_processes() -> io::Result<Vec<u32>> {
    // SAFETY: TH32CS_SNAPPROCESS enumerates process names/IDs without opening
    // individual processes or inspecting their command lines.
    let handle = unsafe { CreateToolhelp32Snapshot(0x00000002, 0) };
    if handle == -1isize as *mut c_void {
        return Err(io::Error::last_os_error());
    }
    let snapshot = Snapshot(handle);
    // SAFETY: all-zero is a valid initial value for these integer-only fields.
    let mut entry: ProcessEntry = unsafe { std::mem::zeroed() };
    entry.size = std::mem::size_of::<ProcessEntry>() as u32;
    let current_name = std::env::current_exe()?
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    let mut pids = Vec::new();
    // SAFETY: the snapshot is valid and entry is writable with the required size.
    let mut found = entry_result(unsafe { Process32FirstW(snapshot.0, &mut entry) })?;
    while found {
        let end = entry
            .exe_file
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(entry.exe_file.len());
        let name = String::from_utf16_lossy(&entry.exe_file[..end]);
        if entry.pid != std::process::id()
            && (name.eq_ignore_ascii_case("ridgecast.exe")
                || current_name
                    .as_ref()
                    .is_some_and(|current| name.eq_ignore_ascii_case(current)))
        {
            pids.push(entry.pid);
        }
        // SAFETY: the same valid snapshot and correctly sized entry remain alive.
        found = entry_result(unsafe { Process32NextW(snapshot.0, &mut entry) })?;
    }
    pids.sort_unstable();
    Ok(pids)
}

fn entry_result(result: i32) -> io::Result<bool> {
    if result != 0 {
        return Ok(true);
    }
    // Capture immediately, before dropping the executable-name String or other
    // locals: allocator calls are allowed to change the thread's last OS error.
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(18) {
        // ERROR_NO_MORE_FILES
        Ok(false)
    } else {
        Err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_space_for_unicode_path_with_missing_parents() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("RidgeCast-设置");
        std::fs::create_dir(&directory).unwrap();
        let space = disk_space(&directory.join("missing").join("settings.json")).unwrap();
        assert_eq!(space.checked_at, directory.canonicalize().unwrap());
        assert!(space.total > 0);
        assert!(space.available <= space.total);
    }

    #[test]
    fn process_snapshot_excludes_self_and_finds_another_copy() {
        struct Child(std::process::Child);
        impl Drop for Child {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let child = Child(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "save_diagnostics::platform::tests::process_probe_child",
                    "--ignored",
                ])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
        let pids = other_processes().unwrap();
        assert!(!pids.contains(&std::process::id()));
        assert!(pids.contains(&child.0.id()));
    }

    #[test]
    #[ignore = "subprocess fixture; launched by process_snapshot_excludes_self_and_finds_another_copy"]
    fn process_probe_child() {
        use std::io::Read;
        let _ = std::io::stdin().read(&mut [0u8; 1]);
    }
}
