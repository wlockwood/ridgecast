//! Surfaces GPU errors on the interface device.
//!
//! The application installs no `log` backend, so wgpu's own error reports (out of
//! memory, device lost, validation failures) are discarded, and the only visible
//! symptom is a later panic inside egui-wgpu with no cause attached. These hooks
//! write the real cause to stderr.

use eframe::egui_wgpu::{self, wgpu};

/// Installs error and device-loss reporting on the render device eframe created.
///
/// Replacing the uncaptured-error handler also removes wgpu's default behaviour of
/// treating every uncaptured error as fatal; the failure is reported and the frame
/// that triggered it is dropped instead.
pub(crate) fn install(render_state: &egui_wgpu::RenderState) {
    let info = render_state.adapter.get_info();
    println!(
        "[GPU] Interface adapter: {} ({:?}, {:?})",
        info.name, info.device_type, info.backend
    );
    render_state
        .device
        .on_uncaptured_error(std::sync::Arc::new(|error: wgpu::Error| {
            eprintln!("[GPU] Uncaptured wgpu error on the interface device: {error}");
        }));
    render_state
        .device
        .set_device_lost_callback(|reason, message| {
            eprintln!("[GPU] Interface device lost ({reason:?}): {message}");
        });
}
