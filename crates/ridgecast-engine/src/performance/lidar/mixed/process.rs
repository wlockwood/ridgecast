//! Process counters include file and device traffic, never physical-disk I/O.
use serde::Serialize;

#[derive(Default)]
pub(super) struct Snapshot {
    cpu_seconds: Option<f64>,
    read_bytes: Option<u64>,
    write_bytes: Option<u64>,
}
#[derive(Serialize)]
pub struct Delta {
    pub cpu_seconds: Option<f64>,
    pub process_io_read_bytes: Option<u64>,
    pub process_io_write_bytes: Option<u64>,
}
impl Snapshot {
    /// Whole-process CPU time and I/O byte counters. All fields are `None` off Windows, and the
    /// whole process is counted, so concurrent unrelated work inflates the delta.
    pub(super) fn capture() -> Self {
        #[cfg(windows)]
        {
            windows::capture()
        }
        #[cfg(not(windows))]
        {
            Self::default()
        }
    }
    pub(super) fn delta(self, before: Self) -> Delta {
        Delta {
            cpu_seconds: self
                .cpu_seconds
                .zip(before.cpu_seconds)
                .map(|(after, before)| (after - before).max(0.0)),
            process_io_read_bytes: self
                .read_bytes
                .zip(before.read_bytes)
                .map(|(after, before)| after.saturating_sub(before)),
            process_io_write_bytes: self
                .write_bytes
                .zip(before.write_bytes)
                .map(|(after, before)| after.saturating_sub(before)),
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::Snapshot;
    use std::ffi::c_void;
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    impl FileTime {
        fn ticks(&self) -> u64 {
            (u64::from(self.high) << 32) | u64::from(self.low)
        }
    }
    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operations: u64,
        write_operations: u64,
        other_operations: u64,
        read_bytes: u64,
        write_bytes: u64,
        other_bytes: u64,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetProcessTimes(
            process: *mut c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn GetProcessIoCounters(process: *mut c_void, counters: *mut IoCounters) -> i32;
    }
    pub(super) fn capture() -> Snapshot {
        let mut creation = FileTime::default();
        let mut exit = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        let mut io = IoCounters::default();
        // All pointers reference correctly sized, writable repr(C) objects.
        // The process pseudo-handle is valid and does not require CloseHandle.
        unsafe {
            let process = GetCurrentProcess();
            let has_io = GetProcessIoCounters(process, &mut io) != 0;
            Snapshot {
                // FILETIME ticks are 100 ns.
                cpu_seconds: (GetProcessTimes(
                    process,
                    &mut creation,
                    &mut exit,
                    &mut kernel,
                    &mut user,
                ) != 0)
                    .then(|| (kernel.ticks() + user.ticks()) as f64 / 10_000_000.0),
                read_bytes: has_io.then_some(io.read_bytes),
                write_bytes: has_io.then_some(io.write_bytes),
            }
        }
    }
}
