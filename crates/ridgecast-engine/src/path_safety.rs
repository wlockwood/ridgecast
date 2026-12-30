//! Lexical checks for paths that reach beyond the local disk.
//!
//! Opening `\\host\share\file` on Windows makes the operating system connect to
//! `host` over SMB (or WebDAV) and offer the signed-in user's NTLM credentials
//! before a single byte of the file is read. A path that arrives inside a file
//! someone else wrote — a vector overlay referenced by a shared network, or an
//! argument chosen by an automation client — must therefore be refused before
//! any filesystem call is made with it, not after.
//!
//! Device namespaces (`\\.\pipe\…`, `\\?\…`) are refused for the same reason:
//! they name things that are not ordinary files. Mapped drive letters are not
//! refused. A user maps a drive deliberately, to a server they already trust.

use std::path::{Component, Path, Prefix};

/// Whether `path` names a network share or an operating-system device rather
/// than a file on a local or mapped drive.
///
/// Purely lexical: nothing is touched on disk or on the network.
pub fn is_remote_or_device(path: &Path) -> bool {
    let text = path.as_os_str().to_string_lossy();
    let normalized = text.replace('\\', "/");
    // `\\host`, `\\?\`, `\\.\` and their forward-slash spellings. Windows accepts
    // `//host/share` as a UNC path too, and on other systems a leading double
    // slash is never needed to name a local file.
    if normalized.starts_with("//")
        || normalized == "/dev"
        || normalized.starts_with("/dev/")
        || normalized == "/proc"
        || normalized.starts_with("/proc/")
    {
        return true;
    }
    // DOS device names remain devices with an extension, including in a folder.
    // Normalize separators so the same lexical policy also works off Windows.
    for part in normalized.split('/') {
        let part = if part.as_bytes().get(1) == Some(&b':') {
            &part[2..]
        } else {
            part
        };
        let name = part.split(['.', ':']).next().unwrap_or("").trim_end();
        let upper = name.to_ascii_uppercase();
        if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || ((upper.starts_with("COM") || upper.starts_with("LPT"))
                && upper.len() == 4
                && matches!(upper.as_bytes()[3], b'1'..=b'9'))
        {
            return true;
        }
    }
    match path.components().next() {
        Some(Component::Prefix(prefix)) => !matches!(prefix.kind(), Prefix::Disk(_)),
        _ => false,
    }
}

/// The reference guard a network file uses when nothing stricter is supplied:
/// local and mapped-drive paths load, network shares and devices do not.
pub fn refuse_remote_reference(path: &Path) -> Result<(), String> {
    if is_remote_or_device(path) {
        return Err(format!(
            "{} is on a network share or names a device. Files referenced from inside a network \
             file are only read from local or mapped drives, because opening a share sends your \
             Windows credentials to whoever runs it. Map the share to a drive letter, or embed \
             the overlay in the network.",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares_and_device_namespaces_are_remote() {
        for raw in [
            r"\\attacker.example\share\roads.kml",
            r"\\?\UNC\attacker.example\share\roads.kml",
            r"\\.\pipe\docker_engine",
            r"\\?\C:\Users\someone\roads.kml",
            "//attacker.example/share/roads.kml",
        ] {
            assert!(is_remote_or_device(Path::new(raw)), "{raw}");
            assert!(refuse_remote_reference(Path::new(raw)).is_err(), "{raw}");
        }
    }

    #[test]
    fn local_and_relative_paths_are_not_remote() {
        for raw in [
            "roads.kml",
            "layers/roads.kml",
            "../roads.kml",
            "/srv/gis/roads.kml",
        ] {
            assert!(!is_remote_or_device(Path::new(raw)), "{raw}");
        }
        #[cfg(windows)]
        for raw in [r"C:\gis\roads.kml", r"Z:\mapped\roads.kml", r"C:roads.kml"] {
            assert!(!is_remote_or_device(Path::new(raw)), "{raw}");
        }
    }

    #[test]
    fn mixed_slash_shares_and_reserved_devices_are_refused() {
        for raw in [
            r"\/attacker.example/share/roads.kml",
            r"/\attacker.example/share/roads.kml",
            "CON.kml",
            "layers/NUL.geojson",
            r"C:\gis\COM1.gpx",
            "LPT9.kmz",
            "/dev/null",
            "/proc/self/mem",
        ] {
            assert!(refuse_remote_reference(Path::new(raw)).is_err(), "{raw}");
        }
    }
}
