//! Coordinate startup with an in-progress installation update.

pub const APPLY_LOCK: &str = ".ridgecast-update-applying";

/// All executable entry points use this before opening a project or cache.
pub fn startup_guard() -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    if executable
        .parent()
        .is_some_and(|directory| directory.join(APPLY_LOCK).exists())
    {
        return Err("An update is applying. Wait for it to finish before launching RidgeCast. If interrupted, repair or use the documented rollback command.".into());
    }
    Ok(())
}
