//! RidgeCast as a library.
//!
//! The desktop application is one consumer of this crate; [`headless`] is the
//! other. Splitting the two apart is what lets an automation client — the
//! `ridgecast-mcp` server in `crates/ridgecast-mcp` — run terrain, propagation
//! and analysis work with no window, no event loop, and no GPU surface.
//!
//! Everything below [`app`] and [`map`] is presentation and needs a live
//! `eframe` context. Everything below [`engine`], [`analysis`], [`graph`] and
//! [`amateur`] does not, and is what [`headless`] is built from.

pub mod amateur;
pub mod analysis;
pub mod app;
pub mod engine;
pub mod graph;
pub mod installed_layout;
pub mod map;
pub mod update;
pub mod version;

// Headless planning modules. These know nothing about the desktop UI and are
// the surface a non-interactive caller drives; `app` re-exports what it needs.
pub mod basemap;
pub mod calc_phases;
pub mod config;
pub mod coverage_bands;
pub mod coverage_eta;
pub mod coverage_preview;
mod coverage_queue;
pub mod coverage_run;
pub mod coverage_terrain;
pub mod coverage_workspace;
#[cfg(windows)]
mod desktop_activation;
pub mod display;
pub mod export_job;
pub mod gis_export;
pub mod jobs;
pub mod link_eval;
pub(crate) mod link_profile;
pub mod link_solve;
pub mod network_file;
pub mod network_recovery;
pub mod node_work;
pub mod offline_area;
pub mod path_safety;
pub mod perf_log;
pub mod performance;
pub mod project_bundle;
pub mod repeater_path;
mod save_diagnostics;
pub mod shortname;
pub mod site_export;
pub mod site_finder_population;
pub mod site_results;
pub mod solve_height;
pub mod timestamp;
mod two_way_coverage;
pub mod vector_layers;

/// The automation surface the `ridgecast-mcp` server is written against.
pub mod headless;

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
    let mut inner_size = [1024.0, 768.0];
    let mut maximized = false;
    let start_time_win = std::time::Instant::now();
    // Read from the working directory, which `installed_layout::prepare_workspace` has
    // already pointed at the per-user workspace for an installed copy.
    if let Ok(content) = std::fs::read_to_string("window_config.json")
        && let Ok(cfg) = serde_json::from_str::<app::WindowConfig>(&content)
    {
        inner_size = [cfg.width, cfg.height];
        maximized = cfg.maximized;
        println!(
            "[Timing] Loaded window_config.json on startup (took {} ms)",
            start_time_win.elapsed().as_millis()
        );
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size(inner_size)
        .with_maximized(maximized)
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
            let mut app = app::RidgeCastApp::new(cc);
            if from_invitation {
                app.open_shared_network_form();
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|error| error.to_string())
}

pub mod offline_task;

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
