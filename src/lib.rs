//! RidgeCast desktop application and re-exports of the shared planning engine.

pub mod app;
pub mod basemap;
pub mod config;
#[cfg(windows)]
mod desktop_activation;
pub mod installed_layout;
pub mod map;
pub mod site_export;
mod site_image;
pub mod update;

pub use ridgecast_engine::{
    amateur, analysis, calc_phases, coverage_bands, coverage_eta, coverage_preview, coverage_run,
    coverage_terrain, coverage_workspace, display, engine, export_job, gis_export, graph, headless,
    jobs, link_eval, link_path, link_solve, network_file, network_recovery, node_work,
    offline_area, offline_task, path_safety, perf_log, performance, portfolio, project_bundle,
    repeater_path, shared_config, shortname, site_finder_population, site_results, slippy,
    solve_height, timestamp, vector_layers, version,
};
pub(crate) use ridgecast_engine::{link_profile, save_diagnostics};

use eframe::egui;

/// Runs the desktop application: opens a window and takes over the thread.
///
/// This is the only entry point that registers a UI thread. See
/// [`engine::terrain::register_main_thread`] for why a headless caller must not.
pub fn run_desktop() -> Result<(), String> {
    run_desktop_for_launch(false, false)
}

/// Opens the desktop after its working directory is prepared by the executable.
#[doc(hidden)]
pub fn run_desktop_for_launch(
    from_invitation: bool,
    installed_default_workspace: bool,
) -> Result<(), String> {
    #[cfg(windows)]
    let signal = if installed_default_workspace {
        match desktop_activation::claim(from_invitation) {
            Ok(desktop_activation::Activation::Forwarded) => return Ok(()),
            Ok(desktop_activation::Activation::Start(signal)) => signal,
            Err(error) if from_invitation => return Err(error.to_string()),
            // A normal desktop launch still works if browser activation is unavailable.
            Err(_) => None,
        }
    } else {
        None
    };
    #[cfg(not(windows))]
    let _ = installed_default_workspace;

    println!("RidgeCast {}", version::short());
    crate::engine::terrain::register_main_thread();
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1024., 768.])
        .with_title(app::window_title(None));
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }

    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    #[cfg(windows)]
    let mut watcher = None;
    eframe::run_native(
        "RidgeCast",
        native_options,
        Box::new(|cc| {
            #[cfg(windows)]
            if let Some(signal) = signal {
                watcher = Some(desktop_activation::watch(signal, cc.egui_ctx.clone())?);
            }
            app::RidgeCastApp::start(cc, from_invitation)
        }),
    )
    .map_err(|error| error.to_string())
}

/// Decodes the embedded application logo into the window icon used by the
/// title bar, the taskbar and the alt-tab switcher.
///
/// The logo is baked into the binary so an installed copy never depends on a
/// file beside the executable. A decode failure is not worth refusing to start
/// over: the window simply keeps the platform's default icon.
fn window_icon() -> Option<egui::IconData> {
    const LOGO_PNG: &[u8] = include_bytes!("../branding/logo-256.png");

    let image = image::load_from_memory_with_format(LOGO_PNG, image::ImageFormat::Png)
        .map_err(|error| eprintln!("Cannot decode the application icon: {error}"))
        .ok()?
        .into_rgba8();
    let (width, height) = image.dimensions();
    Some(egui::IconData {
        rgba: image.into_raw(),
        width,
        height,
    })
}
