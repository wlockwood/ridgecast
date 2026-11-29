//! Keep default projects out of an installed application directory.
use std::path::{Path, PathBuf};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Layout {
    schema_version: u32,
    layout: String,
}

/// The workspace directory to switch into, or `None` to leave the working directory alone.
///
/// `Err` means the marker is malformed or from an unknown schema. A workspace is only chosen
/// when the process started inside the install directory (e.g. a shortcut), where default
/// projects would otherwise be written into the application folder. Pure, for testing.
fn workspace_for_layout(
    marker: &[u8],
    executable_directory: &Path,
    current_directory: &Path,
    local_data: &Path,
    from_invitation: bool,
) -> Result<Option<PathBuf>, String> {
    let layout: Layout = serde_json::from_slice(marker).map_err(|error| error.to_string())?;
    if layout.schema_version != 1 || layout.layout != "per_user" {
        return Err("Unsupported installed layout. Repair the RidgeCast installation.".into());
    }
    // A browser can start the app from an arbitrary working directory.
    Ok(
        (from_invitation || current_directory.starts_with(executable_directory))
            .then(|| local_data.join("RidgeCast").join("workspace")),
    )
}

/// Called before the graphical event loop; portable installations have no marker.
///
/// Side effect: for a per-user install started from its own directory, creates
/// `%LOCALAPPDATA%\RidgeCast\workspace` and makes it the process working directory.
/// Must run before any thread relies on the working directory. Paths are canonicalised so
/// the `starts_with` containment test is not fooled by symlinks or `..`.
pub fn prepare_workspace() -> Result<(), String> {
    prepare_workspace_for_desktop_launch(false).map(|_| ())
}

/// Prepares the working directory and reports whether the installed default is in use.
/// The fixed browser action always uses that default when launched from an installation.
#[doc(hidden)]
pub fn prepare_workspace_for_desktop_launch(from_invitation: bool) -> Result<bool, String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let Some(directory) = executable.parent() else {
        return Ok(false);
    };
    let marker = directory.join("installed-layout.json");
    match std::fs::metadata(&marker) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.to_string()),
        Ok(metadata) if metadata.len() > 4096 => {
            return Err("Installed layout marker is too large.".into());
        }
        Ok(_) => {}
    }
    let local_data = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or("LOCALAPPDATA is unavailable for this per-user installation.")?;
    let directory = directory
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let current = std::env::current_dir()
        .and_then(|path| path.canonicalize())
        .map_err(|error| error.to_string())?;
    if let Some(workspace) = workspace_for_layout(
        &std::fs::read(marker).map_err(|error| error.to_string())?,
        &directory,
        &current,
        &local_data,
        from_invitation,
    )? {
        std::fs::create_dir_all(&workspace).map_err(|error| error.to_string())?;
        std::env::set_current_dir(workspace).map_err(|error| error.to_string())?;
        return Ok(true);
    }
    Ok(local_data
        .join("RidgeCast/workspace")
        .canonicalize()
        .is_ok_and(|workspace| workspace == current))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn installed_launch_uses_user_workspace_and_preserves_explicit_project_directory() {
        let marker = br#"{"schema_version":1,"layout":"per_user"}"#;
        assert_eq!(
            workspace_for_layout(
                marker,
                Path::new("/install/RidgeCast"),
                Path::new("/install/RidgeCast"),
                Path::new("/user/data"),
                false,
            )
            .unwrap(),
            Some(PathBuf::from("/user/data/RidgeCast/workspace"))
        );
        assert_eq!(
            workspace_for_layout(
                marker,
                Path::new("/install/RidgeCast"),
                Path::new("/projects/Radio plan"),
                Path::new("/user/data"),
                false,
            )
            .unwrap(),
            None
        );
        assert!(
            workspace_for_layout(
                br#"{"schema_version":2,"layout":"per_user"}"#,
                Path::new("/app"),
                Path::new("/app"),
                Path::new("/user"),
                false,
            )
            .is_err()
        );
        assert_eq!(
            workspace_for_layout(
                marker,
                Path::new("/install/RidgeCast"),
                Path::new("/Browser/Downloads"),
                Path::new("/user/data"),
                true,
            )
            .unwrap(),
            Some(PathBuf::from("/user/data/RidgeCast/workspace"))
        );
    }
}
