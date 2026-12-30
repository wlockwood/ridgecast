//! Build identity baked in at compile time by `build.rs`.

/// Semantic version from `Cargo.toml`, e.g. `0.1.0`.
pub const PKG_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Short commit hash of the build, with a `-dirty` suffix when the working tree
/// had uncommitted tracked changes. `unknown` when built outside a git checkout.
pub const GIT_HASH: &str = env!("RIDGECAST_GIT_HASH");

/// Author date of the commit the build came from (`YYYY-MM-DD`).
pub const COMMIT_DATE: &str = env!("RIDGECAST_COMMIT_DATE");

/// UTC date the binary was compiled (`YYYY-MM-DD`).
pub const BUILD_DATE: &str = env!("RIDGECAST_BUILD_DATE");

/// One-line build identifier, e.g. `0.1.0 (2026-07-30 f229bb0)`.
pub fn short() -> String {
    format!("{PKG_VERSION} ({COMMIT_DATE} {GIT_HASH})")
}

/// Multi-line build details for bug reports.
pub fn details() -> String {
    format!(
        "RidgeCast {PKG_VERSION}\n\
         Commit: {GIT_HASH} ({COMMIT_DATE})\n\
         Built: {BUILD_DATE}\n\
         Target: {}/{}",
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_version_contains_package_version_and_hash() {
        let s = short();
        assert!(s.starts_with(PKG_VERSION), "unexpected version string: {s}");
        assert!(s.contains(GIT_HASH), "unexpected version string: {s}");
    }

    #[test]
    fn build_date_is_iso_formatted() {
        let parts: Vec<&str> = BUILD_DATE.split('-').collect();
        assert_eq!(parts.len(), 3, "unexpected build date: {BUILD_DATE}");
        assert_eq!(parts[0].len(), 4, "unexpected build date: {BUILD_DATE}");
        assert!(
            parts.iter().all(|p| p.chars().all(|c| c.is_ascii_digit())),
            "unexpected build date: {BUILD_DATE}"
        );
    }
}
