//! Process options shared by the CLI and MCP. Application flags remain with each binary.

use super::{EngineOptions, NetworkAccess};

pub const USAGE_ERROR: u8 = 2;
pub const INTERRUPTED: u8 = 130;

/// Avoid the panic in std::env::args on non-Unicode operating system strings.
pub fn arguments() -> Result<Vec<String>, String> {
    std::env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .map_err(|_| "Arguments must be Unicode.".to_string())
        })
        .collect()
}

pub fn value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next()
        .filter(|s| !s.trim().is_empty() && !s.starts_with("--"))
        .ok_or_else(|| format!("{flag} needs a value"))
}

/// Reject network shares and device names before even asking for file metadata.
pub fn local_path(value: String) -> Result<std::path::PathBuf, String> {
    let path = std::path::PathBuf::from(value);
    if crate::path_safety::is_remote_or_device(&path) {
        return Err("Use a local path or mapped drive.".into());
    }
    Ok(path)
}

impl EngineOptions {
    /// Consume one common option. Unknown flags leave the iterator untouched.
    pub fn parse_flag(
        &mut self,
        flag: &str,
        args: &mut impl Iterator<Item = String>,
    ) -> Result<bool, String> {
        match flag {
            "--offline" => self.access = NetworkAccess::Offline,
            "--gpu" => self.use_gpu = true,
            "--cache-dir" => self.cache_dir = Some(local_path(value(args, flag)?)?),
            "--workspace" => self.workspace = Some(local_path(value(args, flag)?)?),
            _ => return Ok(false),
        }
        Ok(true)
    }
}
