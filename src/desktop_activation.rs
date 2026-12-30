//! Windows handoff for the installed desktop's empty invitation form.
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use windows_sys::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, GetLastError, WAIT_OBJECT_0},
    System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject},
};

pub(crate) enum Activation {
    Forwarded,
    Start(Option<OwnedHandle>),
}

pub(crate) fn claim(from_invitation: bool) -> io::Result<Activation> {
    let executable = std::env::current_exe()?.canonicalize()?;
    let mut hasher = DefaultHasher::new();
    executable.hash(&mut hasher);
    let name = format!(
        "Local\\RidgeCast.OpenSharedNetwork.{:016x}",
        hasher.finish()
    );
    claim_named(&name, from_invitation)
}

fn claim_named(name: &str, from_invitation: bool) -> io::Result<Activation> {
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // SAFETY: name is nul-terminated. A null security descriptor uses the current
    // process token's default ACL. The Local namespace limits it to this session.
    let (handle, last_error) = unsafe {
        let handle = CreateEventW(ptr::null(), 0, 0, name.as_ptr());
        (handle, GetLastError())
    };
    if handle.is_null() {
        return Err(io::Error::from_raw_os_error(last_error as i32));
    }
    // SAFETY: CreateEventW returned a valid handle that must be closed by the caller.
    let event = unsafe { OwnedHandle::from_raw_handle(handle) };
    if last_error != ERROR_ALREADY_EXISTS {
        return Ok(Activation::Start(Some(event)));
    }
    // Ordinary launches have independent documents. The event only routes
    // invitations. Per-document recovery leases arbitrate between processes.
    if !from_invitation {
        return Ok(Activation::Start(None));
    }
    // SAFETY: event owns a valid signalable handle for this call.
    if unsafe { SetEvent(event.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Activation::Forwarded)
}

pub(crate) struct Watcher {
    event: Arc<OwnedHandle>,
    stopped: Arc<AtomicBool>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        // SAFETY: the shared handle remains valid while the waiting thread exits.
        unsafe { SetEvent(self.event.as_raw_handle()) };
    }
}

pub(crate) fn watch(event: OwnedHandle, ctx: egui::Context) -> io::Result<Watcher> {
    let event = Arc::new(event);
    let stopped = Arc::new(AtomicBool::new(false));
    let wait_event = event.clone();
    let wait_stopped = stopped.clone();
    std::thread::Builder::new()
        .name("RidgeCast browser activation".into())
        .spawn(move || {
            loop {
                // SAFETY: the thread holds the shared handle across the wait.
                let result = unsafe { WaitForSingleObject(wait_event.as_raw_handle(), INFINITE) };
                if result != WAIT_OBJECT_0 || wait_stopped.load(Ordering::Acquire) {
                    break;
                }
                defer_request(&ctx);
                ctx.request_repaint();
            }
        })?;
    Ok(Watcher { event, stopped })
}

fn request_id() -> egui::Id {
    egui::Id::new("open_shared_network_from_browser")
}

pub(crate) fn take_request(ctx: &egui::Context) -> bool {
    ctx.data_mut(|data| data.remove_temp::<bool>(request_id()).unwrap_or(false))
}

pub(crate) fn defer_request(ctx: &egui::Context) {
    ctx.data_mut(|data| data.insert_temp(request_id(), true));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_activation_signals_the_existing_listener_without_a_payload() {
        let name = format!(
            "Local\\RidgeCast.OpenSharedNetwork.Test.{}",
            std::process::id()
        );
        let Activation::Start(Some(event)) = claim_named(&name, false).unwrap() else {
            panic!("first launch should own the event");
        };
        let ctx = egui::Context::default();
        let (tx, rx) = std::sync::mpsc::channel();
        ctx.set_request_repaint_callback(move |_| {
            let _ = tx.send(());
        });
        let _watcher = watch(event, ctx.clone()).unwrap();
        assert!(!take_request(&ctx));
        assert!(matches!(
            claim_named(&name, false).unwrap(),
            Activation::Start(None)
        ));
        assert!(matches!(
            claim_named(&name, true).unwrap(),
            Activation::Forwarded
        ));
        rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
        assert!(take_request(&ctx));
        defer_request(&ctx);
        defer_request(&ctx);
        assert!(take_request(&ctx));
        assert!(!take_request(&ctx));
    }
}
