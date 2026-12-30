//! Shared path validation, directory containment, and extension allowlists.
//!
//! Every tool accepting a path or directory argument checks it against this module:
//! 1. Rejects network and device paths (`\\host`, `\\?\`, `\\.\`, `/dev`, `/proc`, and DOS devices).
//! 2. Enforces per-tool file extension allowlists.
//! 3. Resolves the real canonical path (or its parent directory for writes) and requires it
//!    to sit inside an allowed directory, preventing symlink and junction escapes.

use std::path::{Component, Path, PathBuf, Prefix};

/// Allowed directories configuration for the MCP server.
#[derive(Debug, Clone)]
pub struct AllowedDirs {
    canonical_dirs: Vec<PathBuf>,
}

impl AllowedDirs {
    /// Creates a new `AllowedDirs` instance from a list of user-provided paths.
    ///
    /// If `dirs` is empty, defaults to the current working directory (`.`).
    /// All directories are resolved to their canonical paths on disk.
    pub fn new(dirs: Vec<PathBuf>) -> Result<Self, String> {
        let raw_dirs = if dirs.is_empty() {
            vec![
                std::env::current_dir()
                    .map_err(|e| format!("cannot determine current working directory: {e}"))?,
            ]
        } else {
            dirs
        };

        let mut canonical_dirs = Vec::new();
        for dir in raw_dirs {
            let canonical = std::fs::canonicalize(&dir)
                .map_err(|e| format!("allowed directory {:?} cannot be resolved: {e}", dir))?;
            if !canonical.is_dir() {
                return Err(format!("allowed directory {:?} is not a directory", dir));
            }
            canonical_dirs.push(canonical);
        }

        Ok(Self { canonical_dirs })
    }

    /// The list of resolved, canonical allowed directories.
    pub fn canonical_dirs(&self) -> &[PathBuf] {
        &self.canonical_dirs
    }

    /// Checks if a canonical path sits inside at least one allowed directory.
    pub fn is_inside(&self, target: &Path) -> bool {
        self.canonical_dirs
            .iter()
            .any(|allowed| is_contained_in(target, allowed))
    }

    /// Validates a path for reading an existing file.
    ///
    /// - Rejects network and device paths.
    /// - Enforces the extension allowlist.
    /// - Resolves the real canonical path of the file (following symlinks).
    /// - Checks that the file exists and is not a directory.
    /// - Requires the canonical path to sit inside an allowed directory.
    pub fn check_read_path(
        &self,
        raw_path: &str,
        allowed_extensions: &[&str],
    ) -> Result<PathBuf, String> {
        check_forbidden_path_patterns(raw_path)?;
        check_extension(raw_path, allowed_extensions)?;

        let path = Path::new(raw_path);
        let canonical = std::fs::canonicalize(path)
            .map_err(|e| format!("cannot access file {raw_path:?}: {e}"))?;

        if canonical.is_dir() {
            return Err(format!("expected a file, found a directory: {raw_path:?}"));
        }

        if !self.is_inside(&canonical) {
            return Err(format!(
                "path {raw_path:?} is outside allowed directories: [{}]",
                format_allowed_dirs(&self.canonical_dirs)
            ));
        }

        Ok(strip_verbatim_prefix(canonical))
    }

    /// Validates a path for writing a file.
    ///
    /// - Rejects network and device paths.
    /// - Enforces the extension allowlist.
    /// - Resolves the real canonical path of the parent folder and requires it
    ///   to sit inside an allowed directory, preventing symlink escapes.
    /// - If the destination file already exists (or is an existing symlink), resolves
    ///   its canonical target and requires it to sit inside an allowed directory as well.
    pub fn check_write_path(
        &self,
        raw_path: &str,
        allowed_extensions: &[&str],
    ) -> Result<PathBuf, String> {
        check_forbidden_path_patterns(raw_path)?;
        check_extension(raw_path, allowed_extensions)?;

        let path = Path::new(raw_path);
        let file_name = path
            .file_name()
            .ok_or_else(|| format!("invalid filename in path: {raw_path:?}"))?;

        // Parent folder resolution
        let parent = path.parent().unwrap_or(Path::new(""));
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };

        let canonical_parent = std::fs::canonicalize(parent)
            .map_err(|e| format!("cannot resolve parent directory for {raw_path:?}: {e}"))?;

        if !self.is_inside(&canonical_parent) {
            return Err(format!(
                "destination directory for {raw_path:?} is outside allowed directories: [{}]",
                format_allowed_dirs(&self.canonical_dirs)
            ));
        }

        // If the target file/symlink already exists, verify its canonical target is inside
        if path.symlink_metadata().is_ok() {
            let canonical_target = std::fs::canonicalize(path)
                .map_err(|e| format!("cannot resolve existing destination {raw_path:?}: {e}"))?;
            if !self.is_inside(&canonical_target) {
                return Err(format!(
                    "destination file {raw_path:?} resolves outside allowed directories: [{}]",
                    format_allowed_dirs(&self.canonical_dirs)
                ));
            }
            if canonical_target.is_dir() {
                return Err(format!(
                    "destination {raw_path:?} is an existing directory, not a file"
                ));
            }
        }

        let resolved = strip_verbatim_prefix(canonical_parent).join(file_name);
        Ok(resolved)
    }

    /// Validates an output directory path.
    ///
    /// - Rejects network and device paths.
    /// - Resolves the real canonical path of the directory (or its existing ancestor)
    ///   and requires it to sit inside an allowed directory.
    pub fn check_directory_path(&self, raw_path: &str) -> Result<PathBuf, String> {
        check_forbidden_path_patterns(raw_path)?;

        let path = Path::new(raw_path);

        if path.exists() {
            let canonical = std::fs::canonicalize(path)
                .map_err(|e| format!("cannot resolve directory {raw_path:?}: {e}"))?;
            if !self.is_inside(&canonical) {
                return Err(format!(
                    "directory {raw_path:?} is outside allowed directories: [{}]",
                    format_allowed_dirs(&self.canonical_dirs)
                ));
            }
            if !canonical.is_dir() {
                return Err(format!("expected a directory, found a file: {raw_path:?}"));
            }
            Ok(strip_verbatim_prefix(canonical))
        } else {
            // Find the deepest existing ancestor
            let mut current = path.to_path_buf();
            while !current.exists() {
                match current.parent() {
                    Some(p) if !p.as_os_str().is_empty() => current = p.to_path_buf(),
                    _ => {
                        current = PathBuf::from(".");
                        break;
                    }
                }
            }

            let canonical_ancestor = std::fs::canonicalize(&current)
                .map_err(|e| format!("cannot resolve ancestor directory for {raw_path:?}: {e}"))?;

            if !self.is_inside(&canonical_ancestor) {
                return Err(format!(
                    "directory {raw_path:?} is outside allowed directories: [{}]",
                    format_allowed_dirs(&self.canonical_dirs)
                ));
            }

            // Ensure no '..' hops exist in the non-existent relative portion
            for component in path.components() {
                if matches!(component, Component::ParentDir) {
                    return Err(format!(
                        "directory path {raw_path:?} contains illegal '..' traversal"
                    ));
                }
            }

            let relative_suffix = path.strip_prefix(&current).unwrap_or(path);
            let resolved = strip_verbatim_prefix(canonical_ancestor).join(relative_suffix);
            Ok(resolved)
        }
    }

    /// Validate every generated export filename, including raster sidecars. Merely
    /// approving the directory misses existing links at the final names. Writers
    /// must still replace entries atomically to avoid truncating hardlinked files.
    /// Blocking filesystem work; call from an export worker.
    pub fn check_export_paths(&self, directory: &Path, paths: &[PathBuf]) -> Result<(), String> {
        let resolved = self.check_directory_path(&directory.to_string_lossy())?;
        std::fs::create_dir_all(&resolved)
            .map_err(|error| format!("cannot create export directory: {error}"))?;
        self.check_directory_path(&resolved.to_string_lossy())?;
        for path in paths {
            self.check_write_path(
                &path.to_string_lossy(),
                &[
                    ".geojson", ".kml", ".kmz", ".tif", ".tfw", ".png", ".jpg", ".html",
                ],
            )?;
        }
        Ok(())
    }

    /// Validates a Radio Mobile prefix path.
    ///
    /// Accepts a path prefix with either no extension or `.csv`.
    /// Parent folder must resolve inside an allowed directory.
    pub fn check_rm_prefix_path(&self, raw_path: &str) -> Result<PathBuf, String> {
        check_forbidden_path_patterns(raw_path)?;
        check_extension(raw_path, &["", ".csv"])?;

        let path = Path::new(raw_path);
        let file_name = path
            .file_name()
            .ok_or_else(|| format!("invalid filename in path: {raw_path:?}"))?;

        let parent = path.parent().unwrap_or(Path::new(""));
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };

        let canonical_parent = std::fs::canonicalize(parent)
            .map_err(|e| format!("cannot resolve parent directory for {raw_path:?}: {e}"))?;

        if !self.is_inside(&canonical_parent) {
            return Err(format!(
                "directory for {raw_path:?} is outside allowed directories: [{}]",
                format_allowed_dirs(&self.canonical_dirs)
            ));
        }

        let resolved = strip_verbatim_prefix(canonical_parent).join(file_name);
        Ok(resolved)
    }
}

/// Checks that a raw path string is not a network or device path.
pub fn check_forbidden_path_patterns(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("path cannot be empty".to_string());
    }

    if trimmed.contains('\0') {
        return Err("path cannot contain null bytes".to_string());
    }

    // Windows UNC / network paths
    if trimmed.starts_with(r"\\")
        || trimmed.starts_with("//")
        || trimmed.starts_with(r"\/")
        || trimmed.starts_with(r"/\")
    {
        return Err(format!("network paths are not allowed: {raw:?}"));
    }

    // Windows verbatim namespace (\\?\, //?/)
    if trimmed.starts_with(r"\\?\")
        || trimmed.starts_with("//?/")
        || trimmed.starts_with(r"\\?/")
        || trimmed.starts_with(r"//?\")
    {
        return Err(format!("verbatim namespace paths are not allowed: {raw:?}"));
    }

    // Windows device namespace (\\.\, //./)
    if trimmed.starts_with(r"\\.\")
        || trimmed.starts_with("//./")
        || trimmed.starts_with(r"\\./")
        || trimmed.starts_with(r"//.\")
    {
        return Err(format!("device namespace paths are not allowed: {raw:?}"));
    }

    // Unix device / virtual filesystem paths (/dev, /proc, \dev, \proc)
    let normalized = trimmed.replace('\\', "/");
    if normalized == "/dev"
        || normalized.starts_with("/dev/")
        || normalized == "/proc"
        || normalized.starts_with("/proc/")
    {
        return Err(format!("device and system paths are not allowed: {raw:?}"));
    }

    // Check Path::components() for Windows Prefix kinds and reserved DOS device names
    let path = Path::new(trimmed);
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::UNC(..)
                | Prefix::VerbatimUNC(..)
                | Prefix::DeviceNS(..)
                | Prefix::Verbatim(..)
                | Prefix::VerbatimDisk(..) => {
                    return Err(format!("network and device paths are not allowed: {raw:?}"));
                }
                Prefix::Disk(..) => {}
            },
            Component::Normal(comp) => {
                let comp_str = comp.to_string_lossy();
                let stem = Path::new(&*comp_str)
                    .file_stem()
                    .unwrap_or(comp)
                    .to_string_lossy();
                let upper = stem.to_ascii_uppercase();
                if matches!(
                    upper.as_str(),
                    "CON"
                        | "PRN"
                        | "AUX"
                        | "NUL"
                        | "COM1"
                        | "COM2"
                        | "COM3"
                        | "COM4"
                        | "COM5"
                        | "COM6"
                        | "COM7"
                        | "COM8"
                        | "COM9"
                        | "LPT1"
                        | "LPT2"
                        | "LPT3"
                        | "LPT4"
                        | "LPT5"
                        | "LPT6"
                        | "LPT7"
                        | "LPT8"
                        | "LPT9"
                ) {
                    return Err(format!("reserved device names are not allowed: {raw:?}"));
                }
            }
            _ => {}
        }
    }

    Ok(())
}

/// Only local project formats. Online authority files are never project inputs.
pub(crate) const NETWORK_EXTENSIONS: &[&str] = &[".ridgecast", ".json", ".yaml", ".yml"];

/// Checks that a file path satisfies the tool's extension allowlist.
///
/// An empty allowlist accepts anything. Entries may omit the leading dot, and an empty entry
/// means "no extension". Trailing dots and spaces are refused because Windows silently strips
/// them, so `plan.json.` would otherwise name a different file than the one that was checked.
pub fn check_extension(raw: &str, allowed_extensions: &[&str]) -> Result<(), String> {
    if allowed_extensions.is_empty() {
        return Ok(());
    }

    let trimmed = raw.trim();
    if trimmed.ends_with('.') || trimmed.ends_with(' ') {
        return Err(format!(
            "path cannot end with trailing dots or spaces: {raw:?}"
        ));
    }

    let path = Path::new(trimmed);
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let ext_lower = ext.to_ascii_lowercase();

    for allowed in allowed_extensions {
        let clean = allowed.strip_prefix('.').unwrap_or(allowed);
        if clean.is_empty() && ext.is_empty() {
            return Ok(());
        }
        if !clean.is_empty() && clean.eq_ignore_ascii_case(&ext_lower) {
            return Ok(());
        }
    }

    Err(format!(
        "file extension {:?} is not allowed for this operation; allowed extensions: {}",
        if ext.is_empty() { "(none)" } else { ext },
        allowed_extensions
            .iter()
            .map(|ext| if ext.starts_with('.') || ext.is_empty() {
                if ext.is_empty() {
                    "(no extension)".to_string()
                } else {
                    (*ext).to_string()
                }
            } else {
                format!(".{ext}")
            })
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// Strips the Windows extended-length verbatim prefix (`\\?\`) from local drive paths.
///
/// `canonicalize` returns verbatim paths on Windows; stripping keeps results readable and
/// comparable with what a client typed. Other platforms return the path unchanged.
pub fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{stripped}"));
        }
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            let bytes = stripped.as_bytes();
            if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                return PathBuf::from(stripped);
            }
        }
    }
    path
}

/// Tests whether `target` sits inside `dir`. Both should already be canonical.
///
/// Windows compares component by component, ignoring ASCII case, because its filesystems are
/// case-insensitive; elsewhere it is a plain `starts_with`.
pub fn is_contained_in(target: &Path, dir: &Path) -> bool {
    if cfg!(windows) {
        let mut target_comps = target.components();
        for dir_comp in dir.components() {
            match target_comps.next() {
                Some(t_comp) => {
                    if !components_equal_ignore_case(t_comp, dir_comp) {
                        return false;
                    }
                }
                None => return false,
            }
        }
        true
    } else {
        target.starts_with(dir)
    }
}

/// Case-insensitive path-component equality that treats a plain and a verbatim drive prefix
/// for the same letter as equal.
fn components_equal_ignore_case(a: Component, b: Component) -> bool {
    match (a, b) {
        (Component::Normal(na), Component::Normal(nb)) => na
            .to_string_lossy()
            .eq_ignore_ascii_case(&nb.to_string_lossy()),
        (Component::Prefix(pa), Component::Prefix(pb)) => match (pa.kind(), pb.kind()) {
            (Prefix::Disk(da), Prefix::Disk(db)) => da.eq_ignore_ascii_case(&db),
            (Prefix::VerbatimDisk(da), Prefix::VerbatimDisk(db)) => da.eq_ignore_ascii_case(&db),
            (Prefix::Disk(da), Prefix::VerbatimDisk(db))
            | (Prefix::VerbatimDisk(da), Prefix::Disk(db)) => da.eq_ignore_ascii_case(&db),
            (Prefix::UNC(sa, sha), Prefix::UNC(sb, shb)) => {
                sa.to_string_lossy()
                    .eq_ignore_ascii_case(&sb.to_string_lossy())
                    && sha
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&shb.to_string_lossy())
            }
            (Prefix::VerbatimUNC(sa, sha), Prefix::VerbatimUNC(sb, shb)) => {
                sa.to_string_lossy()
                    .eq_ignore_ascii_case(&sb.to_string_lossy())
                    && sha
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&shb.to_string_lossy())
            }
            (Prefix::DeviceNS(da), Prefix::DeviceNS(db)) => da
                .to_string_lossy()
                .eq_ignore_ascii_case(&db.to_string_lossy()),
            (Prefix::Verbatim(va), Prefix::Verbatim(vb)) => va
                .to_string_lossy()
                .eq_ignore_ascii_case(&vb.to_string_lossy()),
            _ => pa == pb,
        },
        (Component::RootDir, Component::RootDir) => true,
        (Component::CurDir, Component::CurDir) => true,
        (Component::ParentDir, Component::ParentDir) => true,
        _ => false,
    }
}

fn format_allowed_dirs(dirs: &[PathBuf]) -> String {
    dirs.iter()
        .map(|d| strip_verbatim_prefix(d.clone()).display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_network_unc_paths() {
        assert!(check_forbidden_path_patterns(r"\\server\share\file.json").is_err());
        assert!(check_forbidden_path_patterns("//server/share/file.json").is_err());
        assert!(check_forbidden_path_patterns(r"\\192.168.1.1\net\file.json").is_err());
    }

    #[test]
    fn rejects_verbatim_namespace_paths() {
        assert!(check_forbidden_path_patterns(r"\\?\C:\secret\file.json").is_err());
        assert!(check_forbidden_path_patterns("//?/C:/secret/file.json").is_err());
    }

    #[test]
    fn rejects_device_namespace_paths() {
        assert!(check_forbidden_path_patterns(r"\\.\COM1").is_err());
        assert!(check_forbidden_path_patterns(r"\\.\PhysicalDrive0").is_err());
        assert!(check_forbidden_path_patterns("//./COM1").is_err());
    }

    #[test]
    fn rejects_unix_device_and_proc_paths() {
        assert!(check_forbidden_path_patterns("/dev/null").is_err());
        assert!(check_forbidden_path_patterns("/dev/urandom").is_err());
        assert!(check_forbidden_path_patterns("/dev").is_err());
        assert!(check_forbidden_path_patterns("/proc/self/mem").is_err());
        assert!(check_forbidden_path_patterns("/proc").is_err());
        assert!(check_forbidden_path_patterns(r"\dev\null").is_err());
        assert!(check_forbidden_path_patterns(r"\proc\cpuinfo").is_err());
    }

    #[test]
    fn rejects_dos_device_names() {
        assert!(check_forbidden_path_patterns("nul").is_err());
        assert!(check_forbidden_path_patterns("NUL").is_err());
        assert!(check_forbidden_path_patterns("con.json").is_err());
        assert!(check_forbidden_path_patterns("foo/aux.csv").is_err());
        assert!(check_forbidden_path_patterns("com1.yaml").is_err());
        assert!(check_forbidden_path_patterns("LPT2").is_err());
    }

    #[test]
    fn allows_normal_local_paths() {
        assert!(check_forbidden_path_patterns("network.json").is_ok());
        assert!(check_forbidden_path_patterns("sub/network.yaml").is_ok());
        assert!(check_forbidden_path_patterns(r"dir\file.yml").is_ok());
    }

    #[test]
    fn extension_allowlist_matching() {
        let exts = NETWORK_EXTENSIONS;
        assert!(check_extension("net.ridgecast", exts).is_ok());
        assert!(check_extension("net.ridgecast-online", exts).is_err());
        assert!(check_extension("net.ridgecast.exe", exts).is_err());
        assert!(check_extension("net.json", exts).is_ok());
        assert!(check_extension("net.JSON", exts).is_ok());
        assert!(check_extension("net.yaml", exts).is_ok());
        assert!(check_extension("net.yml", exts).is_ok());
        assert!(check_extension("path/to/net.json", exts).is_ok());

        assert!(check_extension("net.csv", exts).is_err());
        assert!(check_extension("net.bat", exts).is_err());
        assert!(check_extension("net.exe", exts).is_err());
        assert!(check_extension("net", exts).is_err());
        assert!(check_extension("net.json.bat", exts).is_err());
        assert!(check_extension("net.json.", exts).is_err());
    }

    #[test]
    fn extension_allowlist_csv_only() {
        let exts = &[".csv"];
        assert!(check_extension("links.csv", exts).is_ok());
        assert!(check_extension("LINKS.CSV", exts).is_ok());
        assert!(check_extension("links.json", exts).is_err());
        assert!(check_extension("links.csv.dll", exts).is_err());
    }

    #[test]
    fn extension_allowlist_rm_prefix() {
        let exts = &["", ".csv"];
        assert!(check_extension("seattlenet", exts).is_ok());
        assert!(check_extension("seattlenet_Unit.csv", exts).is_ok());
        assert!(check_extension("seattlenet.json", exts).is_err());
    }

    #[test]
    fn containment_checks_with_tempdir() {
        let temp_dir = std::env::temp_dir().join(format!("ridgecast_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let allowed_sub = temp_dir.join("allowed");
        let forbidden_sub = temp_dir.join("forbidden");
        std::fs::create_dir_all(&allowed_sub).unwrap();
        std::fs::create_dir_all(&forbidden_sub).unwrap();

        let allowed = AllowedDirs::new(vec![allowed_sub.clone()]).unwrap();

        // Write check for non-existent file inside allowed
        let target = allowed_sub.join("out.json");
        let validated = allowed
            .check_write_path(&target.to_string_lossy(), &[".json"])
            .unwrap();
        assert!(validated.ends_with("out.json"));

        // Write check for non-existent file in forbidden directory
        let bad_target = forbidden_sub.join("evil.json");
        assert!(
            allowed
                .check_write_path(&bad_target.to_string_lossy(), &[".json"])
                .is_err()
        );

        // Create an existing file inside allowed
        std::fs::write(&target, "{}").unwrap();
        assert!(
            allowed
                .check_read_path(&target.to_string_lossy(), &[".json"])
                .is_ok()
        );

        // Create an existing file inside forbidden
        let bad_existing = forbidden_sub.join("secret.json");
        std::fs::write(&bad_existing, "secret").unwrap();
        assert!(
            allowed
                .check_read_path(&bad_existing.to_string_lossy(), &[".json"])
                .is_err()
        );

        // Clean up
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn default_allowed_dirs_is_current_dir() {
        let allowed = AllowedDirs::new(vec![]).unwrap();
        let cwd = std::fs::canonicalize(".").unwrap();
        assert_eq!(allowed.canonical_dirs(), &[cwd]);
    }

    #[test]
    fn multiple_allowed_directories() {
        let temp_dir =
            std::env::temp_dir().join(format!("ridgecast_mult_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        let dir1 = temp_dir.join("dir1");
        let dir2 = temp_dir.join("dir2");
        let dir3 = temp_dir.join("dir3");
        std::fs::create_dir_all(&dir1).unwrap();
        std::fs::create_dir_all(&dir2).unwrap();
        std::fs::create_dir_all(&dir3).unwrap();

        let allowed = AllowedDirs::new(vec![dir1.clone(), dir2.clone()]).unwrap();

        let file1 = dir1.join("a.json");
        let file2 = dir2.join("b.yaml");
        let file3 = dir3.join("c.json");

        assert!(
            allowed
                .check_write_path(&file1.to_string_lossy(), &[".json"])
                .is_ok()
        );
        assert!(
            allowed
                .check_write_path(&file2.to_string_lossy(), &[".yaml"])
                .is_ok()
        );
        assert!(
            allowed
                .check_write_path(&file3.to_string_lossy(), &[".json"])
                .is_err()
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn directory_path_validation() {
        let temp_dir =
            std::env::temp_dir().join(format!("ridgecast_dir_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        let allowed_dir = temp_dir.join("allowed");
        let forbidden_dir = temp_dir.join("forbidden");
        std::fs::create_dir_all(&allowed_dir).unwrap();
        std::fs::create_dir_all(&forbidden_dir).unwrap();

        let allowed = AllowedDirs::new(vec![allowed_dir.clone()]).unwrap();

        // Existing directory inside allowed
        assert!(
            allowed
                .check_directory_path(&allowed_dir.to_string_lossy())
                .is_ok()
        );

        // Non-existent directory inside allowed
        let nested_out = allowed_dir.join("new_output");
        assert!(
            allowed
                .check_directory_path(&nested_out.to_string_lossy())
                .is_ok()
        );

        // Directory in forbidden
        assert!(
            allowed
                .check_directory_path(&forbidden_dir.to_string_lossy())
                .is_err()
        );

        // File passed as directory
        let dummy_file = allowed_dir.join("file.txt");
        std::fs::write(&dummy_file, "hi").unwrap();
        assert!(
            allowed
                .check_directory_path(&dummy_file.to_string_lossy())
                .is_err()
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn rm_prefix_path_validation() {
        let temp_dir =
            std::env::temp_dir().join(format!("ridgecast_rm_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        let allowed_dir = temp_dir.join("allowed");
        let forbidden_dir = temp_dir.join("forbidden");
        std::fs::create_dir_all(&allowed_dir).unwrap();
        std::fs::create_dir_all(&forbidden_dir).unwrap();

        let allowed = AllowedDirs::new(vec![allowed_dir.clone()]).unwrap();

        let ok_prefix = allowed_dir.join("network");
        let ok_csv = allowed_dir.join("network_Unit.csv");
        let bad_ext = allowed_dir.join("network.json");
        let bad_dir = forbidden_dir.join("network");

        assert!(
            allowed
                .check_rm_prefix_path(&ok_prefix.to_string_lossy())
                .is_ok()
        );
        assert!(
            allowed
                .check_rm_prefix_path(&ok_csv.to_string_lossy())
                .is_ok()
        );
        assert!(
            allowed
                .check_rm_prefix_path(&bad_ext.to_string_lossy())
                .is_err()
        );
        assert!(
            allowed
                .check_rm_prefix_path(&bad_dir.to_string_lossy())
                .is_err()
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn prefix_boundary_matching() {
        let temp_dir =
            std::env::temp_dir().join(format!("ridgecast_pfx_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        let allowed_dir = temp_dir.join("foo");
        let similar_dir = temp_dir.join("foo_other");
        std::fs::create_dir_all(&allowed_dir).unwrap();
        std::fs::create_dir_all(&similar_dir).unwrap();

        let allowed = AllowedDirs::new(vec![allowed_dir.clone()]).unwrap();

        let similar_file = similar_dir.join("test.json");
        assert!(
            allowed
                .check_write_path(&similar_file.to_string_lossy(), &[".json"])
                .is_err()
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn symlink_escape_rejection() {
        let temp_dir =
            std::env::temp_dir().join(format!("ridgecast_symlink_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        let allowed_dir = temp_dir.join("allowed");
        let secret_dir = temp_dir.join("secret");
        std::fs::create_dir_all(&allowed_dir).unwrap();
        std::fs::create_dir_all(&secret_dir).unwrap();

        let secret_file = secret_dir.join("passwords.json");
        std::fs::write(&secret_file, "{\"admin\":\"secret\"}").unwrap();

        // Try creating a directory symlink: allowed/leak -> secret
        let link_dir = allowed_dir.join("leak");
        #[cfg(windows)]
        let symlink_created = std::os::windows::fs::symlink_dir(&secret_dir, &link_dir).is_ok();
        #[cfg(unix)]
        let symlink_created = std::os::unix::fs::symlink(&secret_dir, &link_dir).is_ok();

        if symlink_created {
            let allowed = AllowedDirs::new(vec![allowed_dir.clone()]).unwrap();
            let escaped_read = link_dir.join("passwords.json");
            let err = allowed.check_read_path(&escaped_read.to_string_lossy(), &[".json"]);
            assert!(
                err.is_err(),
                "Symlink escape reading outside allowed dir must be rejected"
            );

            let escaped_write = link_dir.join("new_file.json");
            let err = allowed.check_write_path(&escaped_write.to_string_lossy(), &[".json"]);
            assert!(
                err.is_err(),
                "Symlink escape writing outside allowed dir must be rejected"
            );
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
