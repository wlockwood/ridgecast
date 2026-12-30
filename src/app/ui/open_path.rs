//! Opening exported files, folders, and browser links through the desktop.
//!
//! The asynchronous helpers keep shell and filesystem work off the UI thread.

use eframe::egui;
use std::path::Path;
use std::process::Command;

fn dispatch_on_worker(work: impl FnOnce() + Send + 'static) -> Result<(), String> {
    std::thread::Builder::new()
        .name("open-path".into())
        .spawn(work)
        .map(|_| ())
        .map_err(|error| format!("Could not start file opener: {error}"))
}

fn errors() -> &'static std::sync::Mutex<std::collections::VecDeque<String>> {
    static ERRORS: std::sync::OnceLock<std::sync::Mutex<std::collections::VecDeque<String>>> =
        std::sync::OnceLock::new();
    ERRORS.get_or_init(Default::default)
}

/// Poll without waiting on a shell or filesystem operation.
pub(crate) fn take_open_error() -> Option<String> {
    errors().try_lock().ok()?.pop_front()
}

fn record_open_error(error: String) {
    let mut errors = errors().lock().unwrap_or_else(|error| error.into_inner());
    if errors.len() == 16 {
        errors.pop_front();
    }
    errors.push_back(error);
}

fn request_open(
    ctx: &egui::Context,
    open: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<(), String> {
    let ctx = ctx.clone();
    dispatch_on_worker(move || {
        if let Err(error) = open() {
            record_open_error(error);
        }
        ctx.request_repaint();
    })
}

/// Dispatch existence checks and shell launch outside the UI thread.
pub(crate) fn open_file_async(ctx: &egui::Context, path: &Path) -> Result<(), String> {
    let path = path.to_path_buf();
    request_open(ctx, move || open_file(&path))
}

pub(crate) fn reveal_in_folder_async(ctx: &egui::Context, path: &Path) -> Result<(), String> {
    let path = path.to_path_buf();
    request_open(ctx, move || reveal_in_folder(&path))
}

/// Opens an app-generated HTTPS URL in the default browser.
pub(crate) fn open_url_async(ctx: &egui::Context, url: String) {
    if let Err(error) = request_open(ctx, move || {
        #[cfg(target_os = "windows")]
        {
            shell_open(url.as_ref())
        }
        #[cfg(not(target_os = "windows"))]
        {
            let target = Path::new(&url);
            spawn(open_command(target), target)
        }
    }) {
        record_open_error(error);
        ctx.request_repaint();
    }
}

#[cfg(target_os = "windows")]
/// Opens `path` with its default application. `Err` means the file is missing or the helper
/// thread could not start; a failure inside the shell is only logged, because it happens later on
/// that thread.
pub(crate) fn open_file(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("{} is no longer there.", path.display()));
    }
    let target = path.as_os_str().to_owned();
    std::thread::Builder::new()
        .name("open-file".to_string())
        .spawn(move || {
            if let Err(error) = shell_open(&target) {
                eprintln!("{error}");
            }
        })
        .map(|_| ())
        .map_err(|error| {
            format!(
                "Could not spawn open thread for {}: {error}",
                path.display()
            )
        })
}

#[cfg(target_os = "windows")]
fn shell_open(target: &std::ffi::OsStr) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    // Call on a worker because shell handlers can block.
    let wide_target: Vec<u16> = target.encode_wide().chain(Some(0)).collect();
    let wide_open: Vec<u16> = std::ffi::OsStr::new("open")
        .encode_wide()
        .chain(Some(0))
        .collect();

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: *mut std::ffi::c_void,
            lpOperation: *const u16,
            lpFile: *const u16,
            lpParameters: *const u16,
            lpDirectory: *const u16,
            nShowCmd: i32,
        ) -> isize;
    }

    // SAFETY: both UTF-16 buffers are NUL-terminated and outlive the call.
    // The optional owner, arguments and working directory may be null.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            wide_open.as_ptr(),
            wide_target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        )
    };
    if result <= 32 {
        return Err(format!(
            "Could not open {}: Windows ShellExecuteW code {result}",
            target.to_string_lossy()
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
/// Opens `path` with its default application. `Err` means the file is missing or the opener
/// could not be launched; the opener's own exit status is not checked.
pub(crate) fn open_file(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("{} is no longer there.", path.display()));
    }
    spawn(open_command(path), path)
}

/// Shows `path` in the system's file manager, selected where the platform
/// supports it and with its parent folder opened where it does not.
pub(crate) fn reveal_in_folder(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("{} is no longer there.", path.display()));
    }
    spawn(reveal_command(path), path)
}

/// Starts `command` without waiting for it, so the UI thread never blocks on the opener.
fn spawn(mut command: Command, path: &Path) -> Result<(), String> {
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Could not open {}: {error}", path.display()))
}

#[cfg(target_os = "windows")]
fn reveal_command(path: &Path) -> Command {
    let mut command = Command::new("explorer");
    // `/select,<path>` is one argument, and Explorer parses the path itself --
    // passing it as a separate argument opens the folder without selecting.
    command.arg(format!("/select,{}", path.display()));
    command
}

#[cfg(target_os = "macos")]
fn open_command(path: &Path) -> Command {
    let mut command = Command::new("open");
    command.arg(path);
    command
}

#[cfg(target_os = "macos")]
fn reveal_command(path: &Path) -> Command {
    let mut command = Command::new("open");
    command.arg("-R").arg(path);
    command
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn open_command(path: &Path) -> Command {
    let mut command = Command::new("xdg-open");
    command.arg(path);
    command
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn reveal_command(path: &Path) -> Command {
    // No portable "select this file" exists across Linux file managers, so the
    // containing folder is the honest best effort.
    let mut command = Command::new("xdg-open");
    command.arg(parent_or_self(path));
    command
}

/// The folder holding `path`, falling back to `path` itself for a path with no
/// parent (a bare filename, or a filesystem root).
#[cfg(any(test, not(any(target_os = "windows", target_os = "macos"))))]
fn parent_or_self(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filesystem_and_shell_work_run_off_the_calling_thread() {
        let caller = std::thread::current().id();
        let (sender, receiver) = std::sync::mpsc::channel();
        dispatch_on_worker(move || {
            sender.send(std::thread::current().id()).unwrap();
        })
        .unwrap();
        assert_ne!(
            receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            caller
        );
    }

    /// A missing file has to be reported rather than handed to the shell, which
    /// would either do nothing visible or pop an error of its own.
    #[test]
    fn a_missing_file_is_refused() {
        let path = std::env::temp_dir().join("ridgecast-no-such-export-9f3c1a.png");
        let _ = std::fs::remove_file(&path);
        assert!(open_file(&path).is_err());
        assert!(reveal_in_folder(&path).is_err());
    }

    #[test]
    fn missing_file_with_shell_metacharacters_is_safely_refused() {
        let path = std::env::temp_dir().join("test_file_&_spec%ial^(1) <dir>.png");
        assert!(open_file(&path).is_err());
        assert!(reveal_in_folder(&path).is_err());
    }

    #[test]
    fn a_bare_filename_falls_back_to_itself() {
        assert_eq!(
            parent_or_self(Path::new("coverage.png")),
            Path::new("coverage.png")
        );
        assert_eq!(
            parent_or_self(Path::new("/tmp/maps/coverage.png")),
            Path::new("/tmp/maps")
        );
    }
}
