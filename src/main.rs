//! Native application entry point.
//!
//! The event loop lives in the desktop library. Automation clients depend
//! directly on the UI-free `ridgecast-engine` crate.

fn main() {
    let argument = std::env::args_os().nth(1);
    let command = argument.as_deref().and_then(std::ffi::OsStr::to_str);
    // The `--rollback-verified-update` and `--apply-verified-update` modes are internal: the
    // updater launches a copy of the executable from outside the install directory (Windows
    // locks a running exe) to replace the installed files. They are absent from `--help`, and
    // they run before `startup_guard` because they must work while an update is half-applied.
    if command == Some("--rollback-update") {
        if let Err(error) = ridgecast::update::launch_rollback() {
            eprintln!("Cannot start rollback: {error}");
            std::process::exit(1)
        }
        return;
    }
    if command == Some("--rollback-verified-update") {
        let path = std::env::args_os().nth(2);
        let outcome = path
            .as_ref()
            .ok_or("Missing installation directory.".to_string())
            .and_then(|path| ridgecast::update::rollback_helper(std::path::Path::new(path)));
        if let Some(path) = &path {
            ridgecast::update::record_helper_outcome(std::path::Path::new(path), &outcome);
        }
        if let Err(error) = outcome {
            eprintln!("Rollback failed: {error}");
            std::process::exit(1)
        }
        return;
    }
    if command == Some("--apply-verified-update") {
        let arguments: Vec<_> = std::env::args_os().skip(2).collect();
        let outcome = match arguments.as_slice() {
            [installation, staging] => ridgecast::update::apply_helper(
                std::path::Path::new(installation),
                std::path::Path::new(staging),
            ),
            _ => Err("Update helper requires installation and staging directories.".into()),
        };
        if let Some(installation) = arguments.first() {
            ridgecast::update::record_helper_outcome(std::path::Path::new(installation), &outcome);
        }
        if let Err(error) = outcome {
            eprintln!("Update failed: {error}");
            std::process::exit(1);
        }
        return;
    }
    match command {
        Some("--version" | "-V") => {
            println!("RidgeCast {}", ridgecast::version::short());
            return;
        }
        Some("--help" | "-h") => {
            println!(
                "RidgeCast desktop radio network planner\n\nUsage: ridgecast [--help | --version | --rollback-update]\n\nLaunch without arguments to open the desktop. Use ridgecast-cli for planning commands or ridgecast-mcp for assistant automation. --rollback-update waits for desktop, MCP and CLI shutdown then restores the last journaled update."
            );
            return;
        }
        _ => {}
    }
    if let Err(error) = ridgecast::update::startup_guard() {
        eprintln!("Cannot start RidgeCast: {error}");
        std::process::exit(1);
    }
    // The installer passes a fixed switch. Invitation URLs are pasted in the form.
    let from_invitation = command == Some("--open-shared-network");
    let installed_default =
        match ridgecast::installed_layout::prepare_workspace_for_desktop_launch(from_invitation) {
            Ok(installed_default) => installed_default,
            Err(error) => {
                eprintln!("Cannot prepare the installed workspace: {error}");
                std::process::exit(1);
            }
        };
    if let Err(error) = ridgecast::run_desktop_for_launch(from_invitation, installed_default) {
        eprintln!(
            "Failed to initialize the graphical user interface: {}",
            error
        );
        eprintln!(
            "This application requires a desktop environment (X11 or Wayland on Linux, Windows, or macOS)."
        );
        eprintln!(
            "If you are running in a headless environment (like a remote dev container or SSH session), a GUI cannot be displayed."
        );
        std::process::exit(1);
    }
}
