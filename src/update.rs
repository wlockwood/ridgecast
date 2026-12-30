//! Authenticated, bounded portable updates. Release trust is compiled into the app.
//!
//! Flow: `discover` fetches the GitHub release feed and an Ed25519-signed manifest, then
//! `download_and_stage` checks the archive against the signed size and SHA-256 and unpacks it into
//! a fresh staging directory. `launch_installer` runs a copy of this binary as a helper
//! (`apply_helper`) that waits for the app to exit and swaps files under a journal so `rollback`
//! can restore them. Network calls block and belong on a worker. Operator setup is in
//! `packaging/README.md`; the user-facing view is in `docs/how-to/install-and-run.md`.
use ring::signature::{self, KeyPair};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const REPOSITORY: &str = "wlockwood/ridgecast";
pub const MANIFEST_ASSET: &str = "RidgeCast-update-manifest.json";
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
pub const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_EXPANDED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_FILES: usize = 4096;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifest {
    pub schema_version: u32,
    pub version: String,
    pub platform: String,
    pub asset_name: String,
    pub asset_url: String,
    pub asset_sha256: String,
    pub asset_bytes: u64,
    pub notes: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
/// The on-the-wire manifest. The signature covers the `serde_json` serialization of `manifest`
/// (field declaration order, no whitespace), not the received bytes, so signer and verifier must
/// keep `ReleaseManifest` field order identical.
pub struct SignedManifest {
    pub key_id: String,
    pub manifest: ReleaseManifest,
    pub signature_hex: String,
}

/// A manifest whose signature and fields were checked. `signed_bytes` is the original envelope,
/// kept so the helper process can re-verify it independently after staging.
#[derive(Clone, Debug)]
pub struct VerifiedRelease {
    manifest: ReleaseManifest,
    signed_bytes: Vec<u8>,
}
impl VerifiedRelease {
    pub fn manifest(&self) -> &ReleaseManifest {
        &self.manifest
    }
}

pub fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
pub fn hex_decode<const N: usize>(text: &str) -> Result<[u8; N], String> {
    if text.len() != N * 2 || !text.is_ascii() {
        return Err("Incorrect hexadecimal length.".into());
    }
    let mut bytes = [0; N];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16)
            .map_err(|_| "Invalid hexadecimal value.")?;
    }
    Ok(bytes)
}
pub fn key_id(key: &[u8; 32]) -> String {
    hex_encode(&Sha256::digest(key))
}

/// No feed-provided key or user preference can replace this application trust root.
pub fn bundled_key() -> Result<[u8; 32], String> {
    let value = option_env!("RIDGECAST_RELEASE_PUBLIC_KEY_HEX")
        .filter(|value|!value.is_empty())
        .ok_or("Automatic updates are unavailable: this build has no pinned release public key. Use manual installation.")?;
    hex_decode(value)
}

/// The one platform id releases are published for today.
pub const RELEASE_PLATFORM: &str = "windows-x64";

/// Platform id this build can update itself to; `"unsupported"` never matches a manifest.
fn platform() -> &'static str {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        RELEASE_PLATFORM
    } else {
        "unsupported"
    }
}

/// Checks the manifest against what this repository would publish, returning the parsed version.
/// The asset name and URL must equal the exact expected strings for the repository, version and
/// platform, so a signed manifest cannot redirect the download elsewhere.
fn validate_manifest(
    manifest: &ReleaseManifest,
    expected_platform: &str,
) -> Result<semver::Version, String> {
    if manifest.schema_version != 1 {
        return Err("Unsupported update manifest version.".into());
    }
    let version = semver::Version::parse(&manifest.version).map_err(|error| error.to_string())?;
    if !version.build.is_empty() {
        return Err("Release update versions must omit build metadata.".into());
    }
    if manifest.platform != expected_platform || expected_platform == "unsupported" {
        return Err("Update architecture/platform does not match this application.".into());
    }
    let expected_name = format!("RidgeCast-v{version}-{expected_platform}.zip");
    let expected_url =
        format!("https://github.com/{REPOSITORY}/releases/download/v{version}/{expected_name}");
    if manifest.asset_name != expected_name || manifest.asset_url != expected_url {
        return Err("Update asset does not match the repository, version and platform.".into());
    }
    if manifest.asset_bytes == 0
        || manifest.asset_bytes > MAX_ARCHIVE_BYTES
        || manifest.notes.len() > 32 * 1024
    {
        return Err("Update asset/notes exceed limits.".into());
    }
    hex_decode::<32>(&manifest.asset_sha256)?;
    Ok(version)
}

/// Parses a signed envelope and returns the manifest only if it is size-bounded, signed by `key`,
/// and passes `validate_manifest`. Every failure is an `Err` with a user-presentable message.
pub fn verify_manifest(
    bytes: &[u8],
    key: &[u8; 32],
    expected_platform: &str,
) -> Result<ReleaseManifest, String> {
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err("Update manifest exceeds its size limit.".into());
    }
    let envelope: SignedManifest =
        serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    if envelope.key_id != key_id(key) {
        return Err("The update was signed by an untrusted release key.".into());
    }
    let canonical = serde_json::to_vec(&envelope.manifest).map_err(|error| error.to_string())?;
    let sig = hex_decode::<64>(&envelope.signature_hex)?;
    signature::UnparsedPublicKey::new(&signature::ED25519, key)
        .verify(&canonical, &sig)
        .map_err(|_| "Release manifest signature verification failed.")?;
    validate_manifest(&envelope.manifest, expected_platform)?;
    Ok(envelope.manifest)
}

/// Packaging only; the caller supplies private key material from outside the repository.
pub fn sign_manifest(manifest: ReleaseManifest, pkcs8: &[u8]) -> Result<SignedManifest, String> {
    validate_manifest(&manifest, RELEASE_PLATFORM)?;
    let key = signature::Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8)
        .map_err(|_| "Invalid Ed25519 PKCS#8 signing key.")?;
    let public: [u8; 32] = key
        .public_key()
        .as_ref()
        .try_into()
        .map_err(|_| "Invalid Ed25519 public key.")?;
    let canonical = serde_json::to_vec(&manifest).map_err(|error| error.to_string())?;
    Ok(SignedManifest {
        key_id: key_id(&public),
        signature_hex: hex_encode(key.sign(&canonical).as_ref()),
        manifest,
    })
}

/// Strictly newer by semver precedence; a prerelease manifest only counts when
/// `include_prereleases` is set. Equal versions are not newer.
pub fn is_newer(
    manifest: &ReleaseManifest,
    current: &str,
    include_prereleases: bool,
) -> Result<bool, String> {
    let next = semver::Version::parse(&manifest.version).map_err(|error| error.to_string())?;
    let current = semver::Version::parse(current).map_err(|error| error.to_string())?;
    Ok(next > current && (include_prereleases || next.pre.is_empty()))
}

#[derive(Clone)]
pub struct UpdateRequest {
    pub offline: bool,
    pub include_prereleases: bool,
    pub control: crate::export_job::ExportControl,
    generation: u64,
}
impl UpdateRequest {
    pub fn new(
        offline: bool,
        include_prereleases: bool,
        control: crate::export_job::ExportControl,
    ) -> Self {
        Self {
            offline,
            include_prereleases,
            control,
            generation: crate::engine::download_tracker::cancel_all_generation(),
        }
    }

    fn check(&self) -> Result<(), String> {
        use crate::engine::download_tracker::{self, DownloadControlState};
        self.control.check()?;
        if self.offline || download_tracker::control_state() == DownloadControlState::Offline {
            return Err("Work Offline is enabled; update network requests are disabled.".into());
        }
        if !download_tracker::is_cancel_generation_current(self.generation) {
            return Err("Update work canceled.".into());
        }
        Ok(())
    }

    fn dispatch<T>(&self, send: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        use crate::engine::download_tracker::{self, DownloadControlState};
        self.check()?;
        if download_tracker::control_state() == DownloadControlState::Paused {
            return Err("Resume downloads to request RidgeCast updates.".into());
        }
        download_tracker::with_task_cancellation(self.control.flag.clone(), || {
            if download_tracker::begin_download_for_generation(self.generation).is_none() {
                self.check()?;
                return Err("Update request was canceled before dispatch.".into());
            }
            self.check()?;
            send()
        })
    }
}

/// Reads to the end but fails once more than `limit` bytes arrive, so a hostile or broken server
/// cannot exhaust memory. Checks `control` for cancellation between 64 KiB reads.
fn read_bounded(
    mut reader: impl Read,
    limit: u64,
    control: &crate::export_job::ExportControl,
) -> Result<Vec<u8>, String> {
    let mut result = Vec::new();
    let mut chunk = [0; 64 * 1024];
    loop {
        control.check()?;
        let length = reader.read(&mut chunk).map_err(|error| error.to_string())?;
        if length == 0 {
            break;
        }
        if result.len() as u64 + length as u64 > limit {
            return Err("Update response exceeds its size limit.".into());
        }
        result.extend_from_slice(&chunk[..length]);
    }
    Ok(result)
}

fn client(request: &UpdateRequest) -> Result<reqwest::blocking::Client, String> {
    let request = request.clone();
    reqwest::blocking::Client::builder()
        .user_agent("RidgeCast-release-updater")
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::custom(
            move |attempt| match request.dispatch(|| Ok(())) {
                Ok(()) => reqwest::redirect::Policy::limited(10).redirect(attempt),
                Err(error) => attempt.error(error),
            },
        ))
        .build()
        .map_err(|error| error.to_string())
}

/// Picks the release and returns `(manifest asset URL, tag)` from the GitHub feed. With
/// prereleases the feed is a list and the highest published semver tag wins; otherwise it is the
/// `/latest` object, which must be a published stable release. The asset URL must match the
/// repository and tag exactly; the feed itself is untrusted until the manifest signature checks.
fn select_manifest_asset(
    bytes: &[u8],
    include_prereleases: bool,
) -> Result<(String, String), String> {
    let feed: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    let release = if include_prereleases {
        feed.as_array()
            .ok_or("Expected a release list.")?
            .iter()
            .filter(|release| release["draft"].as_bool() == Some(false))
            .filter_map(|release| {
                release["tag_name"]
                    .as_str()
                    .and_then(|tag| tag.strip_prefix('v'))
                    .and_then(|version| semver::Version::parse(version).ok())
                    .map(|version| (version, release))
            })
            .max_by(|(left, _), (right, _)| left.cmp(right))
            .map(|(_, release)| release)
            .ok_or("No published semantic-version releases are available.")?
    } else {
        if feed["draft"].as_bool() != Some(false) || feed["prerelease"].as_bool() != Some(false) {
            return Err("The stable feed did not return a published stable release.".into());
        }
        &feed
    };
    let tag = release["tag_name"].as_str().ok_or("Missing release tag.")?;
    let version = semver::Version::parse(
        tag.strip_prefix('v')
            .ok_or("Expected a versioned release tag.")?,
    )
    .map_err(|error| error.to_string())?;
    if !include_prereleases && !version.pre.is_empty() {
        return Err("Stable release feed returned a prerelease tag.".into());
    }
    let asset = release["assets"]
        .as_array()
        .and_then(|assets| {
            assets
                .iter()
                .find(|asset| asset["name"].as_str() == Some(MANIFEST_ASSET))
        })
        .ok_or("The release has no signed update manifest. Use manual installation.")?;
    let url = asset["browser_download_url"]
        .as_str()
        .ok_or("Missing release manifest URL.")?;
    if url != format!("https://github.com/{REPOSITORY}/releases/download/{tag}/{MANIFEST_ASSET}") {
        return Err("The release manifest URL does not match the repository/tag.".into());
    }
    Ok((url.to_owned(), tag.to_owned()))
}

/// Checks GitHub for a newer signed release. `Ok(None)` means up to date; `Err` covers offline
/// mode, cancellation, network failure, and any authenticity failure. Blocking network I/O; call
/// from a worker. The tag must equal the signed version so a stale tag cannot front a new manifest.
pub fn discover(request: &UpdateRequest) -> Result<Option<VerifiedRelease>, String> {
    request.check()?;
    let key = bundled_key()?;
    let client = client(request)?;
    discover_with(request, &key, |url, limit| {
        let response = client
            .get(url)
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .map_err(|error| error.to_string())?;
        read_bounded(response, limit, &request.control)
    })
}

fn discover_with(
    request: &UpdateRequest,
    key: &[u8; 32],
    mut fetch: impl FnMut(&str, u64) -> Result<Vec<u8>, String>,
) -> Result<Option<VerifiedRelease>, String> {
    let suffix = if request.include_prereleases {
        "?per_page=10"
    } else {
        "/latest"
    };
    let feed = format!("https://api.github.com/repos/{REPOSITORY}/releases{suffix}");
    let bytes = request.dispatch(|| fetch(&feed, 1024 * 1024))?;
    let (url, tag) = select_manifest_asset(&bytes, request.include_prereleases)?;
    let bytes = request.dispatch(|| fetch(&url, MAX_MANIFEST_BYTES))?;
    let manifest = verify_manifest(&bytes, key, platform())?;
    if tag != format!("v{}", manifest.version) {
        return Err("The release tag differs from its signed version.".into());
    }
    Ok(is_newer(
        &manifest,
        crate::version::PKG_VERSION,
        request.include_prereleases,
    )?
    .then_some(VerifiedRelease {
        manifest,
        signed_bytes: bytes,
    }))
}

/// A downloaded, digest-checked and unpacked release. Files live under `root/payload`; dropping
/// the value deletes `root` unless `launch_installer` has taken ownership of it.
pub struct StagedUpdate {
    pub manifest: ReleaseManifest,
    pub root: tempfile::TempDir,
}

/// Payloads are verified before archive parsing and extracted only into a fresh directory.
///
/// The archive is streamed to disk while hashing, rejecting anything over the signed size. Zip
/// entries are then limited to an allowlist under a top-level `RidgeCast/` folder, with a cap on
/// entry count and expanded size, and no duplicates (case-insensitive), symlinks, or Windows
/// reserved names. Blocking disk I/O; call from a worker.
pub fn stage_archive(
    manifest: ReleaseManifest,
    archive: impl Read,
    control: &crate::export_job::ExportControl,
) -> Result<StagedUpdate, String> {
    stage_archive_with_progress(manifest, archive, control, |_| Ok(()))
}

#[derive(Clone, Copy)]
pub(crate) enum UpdateProgress {
    Downloading { received: u64, signed_total: u64 },
    VerifyingAndStaging,
}

fn stage_archive_with_progress(
    manifest: ReleaseManifest,
    mut archive: impl Read,
    control: &crate::export_job::ExportControl,
    mut progress: impl FnMut(UpdateProgress) -> Result<(), String>,
) -> Result<StagedUpdate, String> {
    validate_manifest(&manifest, RELEASE_PLATFORM)?;
    let directory = tempfile::Builder::new()
        .prefix("ridgecast-verified-update-")
        .tempdir()
        .map_err(|error| error.to_string())?;
    let archive_path = directory.path().join("release.zip");
    let mut output = std::fs::File::create(&archive_path).map_err(|error| error.to_string())?;
    let mut digest = Sha256::new();
    let mut size = 0u64;
    let mut chunk = [0; 64 * 1024];
    loop {
        control.check()?;
        progress(UpdateProgress::Downloading {
            received: size,
            signed_total: manifest.asset_bytes,
        })?;
        let length = archive
            .read(&mut chunk)
            .map_err(|error| error.to_string())?;
        if length == 0 {
            break;
        }
        size += length as u64;
        if size > manifest.asset_bytes {
            return Err("Downloaded asset exceeds its signed size.".into());
        }
        digest.update(&chunk[..length]);
        output
            .write_all(&chunk[..length])
            .map_err(|error| error.to_string())?;
    }
    progress(UpdateProgress::VerifyingAndStaging)?;
    if size != manifest.asset_bytes
        || hex_encode(&digest.finalize()) != manifest.asset_sha256.to_lowercase()
    {
        return Err("Downloaded asset digest/size does not match the signed manifest.".into());
    }
    output.sync_all().map_err(|error| error.to_string())?;
    drop(output);
    let mut zip = zip::ZipArchive::new(
        std::fs::File::open(&archive_path).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    if zip.len() > MAX_FILES {
        return Err("Update archive has too many entries.".into());
    }
    let mut total = 0u64;
    let mut names = std::collections::HashSet::new();
    for index in 0..zip.len() {
        control.check()?;
        let mut file = zip.by_index(index).map_err(|error| error.to_string())?;
        let path = file
            .enclosed_name()
            .ok_or("Update archive contains an unsafe path.")?;
        let relative = path
            .strip_prefix("RidgeCast")
            .map_err(|_| "Update archive has an unexpected root.")?;
        let name = relative.to_string_lossy().replace('\\', "/");
        if name.is_empty() && file.is_dir() {
            continue;
        }
        if !safe_relative_name(&name)
            || !names.insert(name.to_lowercase())
            || file
                .unix_mode()
                .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            return Err("Update archive has duplicate/unsupported paths or symbolic links.".into());
        }
        let allowed = matches!(
            name.as_str(),
            "ridgecast.exe"
                | "ridgecast-mcp.exe"
                | "ridgecast-cli.exe"
                | "LICENSE"
                | "README.md"
                | "THIRD_PARTY_NOTICES.md"
                | "installed-layout.json"
                | "example-seattlenet.yaml"
        ) || name == "docs"
            || name.starts_with("docs/");
        if !allowed {
            return Err(format!("Unexpected update payload entry: {name}"));
        }
        total = total
            .checked_add(file.size())
            .ok_or("Update archive size overflow.")?;
        if total > MAX_EXPANDED_BYTES {
            return Err("Update archive expands beyond its size limit.".into());
        }
        let destination = directory.path().join("payload").join(relative);
        if file.is_dir() {
            std::fs::create_dir_all(destination).map_err(|error| error.to_string())?;
            continue;
        }
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let out = std::fs::File::create(destination).map_err(|error| error.to_string())?;
        let mut out = control.writer(out);
        std::io::copy(&mut file, &mut out).map_err(|error| error.to_string())?;
    }
    for required in [
        "ridgecast.exe",
        "ridgecast-mcp.exe",
        "ridgecast-cli.exe",
        "LICENSE",
        "README.md",
        "docs/README.md",
    ] {
        if !directory.path().join("payload").join(required).is_file() {
            return Err(format!("Update payload is missing {required}."));
        }
    }
    control.check()?;
    Ok(StagedUpdate {
        manifest,
        root: directory,
    })
}

/// Re-verifies the manifest, downloads its archive and stages it, then stores the signed manifest
/// beside the payload so the helper can verify it again after the app exits. Worker thread only.
pub fn download_and_stage(
    release: &VerifiedRelease,
    request: &UpdateRequest,
) -> Result<StagedUpdate, String> {
    download_and_stage_with_progress(release, request, |_| {})
}

pub(crate) fn download_and_stage_with_progress(
    release: &VerifiedRelease,
    request: &UpdateRequest,
    mut progress: impl FnMut(UpdateProgress),
) -> Result<StagedUpdate, String> {
    request.check()?;
    let manifest = verify_manifest(&release.signed_bytes, &bundled_key()?, platform())?;
    validate_manifest(&manifest, platform())?;
    let client = client(request)?;
    let response = request.dispatch(|| {
        client
            .get(&manifest.asset_url)
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .map_err(|error| error.to_string())
    })?;
    let staged = stage_archive_with_progress(manifest, response, &request.control, |state| {
        request.check()?;
        progress(state);
        Ok(())
    })?;
    std::fs::write(
        staged.root.path().join("manifest.json"),
        &release.signed_bytes,
    )
    .map_err(|error| error.to_string())?;
    Ok(staged)
}

/// One installed file touched by an update. `previous` records whether a file existed before, and
/// its hash lets rollback prove the backup copy was not altered.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplacementEntry {
    relative: String,
    previous: bool,
    previous_sha256: Option<String>,
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
/// Write-ahead record of an in-progress replacement. An entry is saved before its file is
/// replaced, so after a crash `rollback` knows every file that may have changed. `completed` is
/// set only after the last file.
struct ReplacementJournal {
    version: u32,
    backup_directory: String,
    completed: bool,
    entries: Vec<ReplacementEntry>,
}
const JOURNAL: &str = ".ridgecast-update-journal.json";
use ridgecast_engine::installation::APPLY_LOCK;
pub use ridgecast_engine::installation::startup_guard;
#[derive(serde::Serialize, serde::Deserialize)]
struct LockOwner {
    process_id: u32,
}
struct InstallationLock {
    file: Option<std::fs::File>,
    path: PathBuf,
}
impl Drop for InstallationLock {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.path);
    }
}
/// Takes the exclusive apply lock for an installation directory (released on drop). With
/// `recover_stale`, an existing lock file is cleared if its recorded owner process is gone,
/// which only the rollback helper does; the apply path never steals a lock.
fn lock_installation(installation: &Path, recover_stale: bool) -> Result<InstallationLock, String> {
    let path = installation.join(APPLY_LOCK);
    if recover_stale && path.exists() {
        // Active Windows helpers hold this file with exclusive sharing, so it
        // cannot be read or renamed by a concurrent recovery helper.
        let bytes = read_small(&path, 4096)?;
        if let Ok(owner) = serde_json::from_slice::<LockOwner>(&bytes) {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                let script = tempfile::Builder::new()
                    .suffix(".ps1")
                    .tempfile()
                    .map_err(|error| error.to_string())?
                    .into_temp_path();
                // Exit 1 means the lock owner is still alive, so the lock is not stale.
                std::fs::write(&*script,"param([int]$OwnerProcessId)\n$updateOwnerProcess=Get-Process -Id $OwnerProcessId -ErrorAction SilentlyContinue\nif ($null -ne $updateOwnerProcess) {exit 1} else {exit 0}\n").map_err(|error|error.to_string())?;
                let status = std::process::Command::new("powershell.exe")
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-ExecutionPolicy",
                        "Bypass",
                        "-File",
                    ])
                    .arg(&*script)
                    .arg("-OwnerProcessId")
                    .arg(owner.process_id.to_string())
                    .creation_flags(0x08000000)
                    .status()
                    .map_err(|error| error.to_string())?;
                if !status.success() {
                    return Err("An update helper is still running; wait before rollback.".into());
                }
            }
            #[cfg(not(windows))]
            {
                let _ = owner;
                return Err("Stale-lock recovery requires Windows.".into());
            }
        }
        let quarantine = tempfile::Builder::new()
            .prefix(".ridgecast-stale-lock-")
            .tempdir_in(installation)
            .map_err(|error| error.to_string())?;
        std::fs::rename(&path, quarantine.path().join("owner.json"))
            .map_err(|error| error.to_string())?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    let mut file = options
        .open(&path)
        .map_err(|error| format!("Cannot lock update installation: {error}"))?;
    let bytes = serde_json::to_vec(&LockOwner {
        process_id: std::process::id(),
    })
    .map_err(|error| error.to_string())?;
    file.write_all(&bytes).map_err(|error| error.to_string())?;
    file.sync_all().map_err(|error| error.to_string())?;
    Ok(InstallationLock {
        file: Some(file),
        path,
    })
}

/// True for a forward-slash relative path that is safe to create on Windows: no drive letters,
/// backslashes, `..`, absolute roots, trailing dots or spaces, or reserved device names
/// (`CON`, `NUL`, `COM1`...), including with an extension such as `NUL.txt`.
fn safe_relative_name(name: &str) -> bool {
    let path = Path::new(name);
    !name.is_empty()
        && !name.contains([':', '\\'])
        && !path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
        && name.split('/').filter(|part| !part.is_empty()).all(|part| {
            let base = part
                .split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            !part.ends_with(['.', ' '])
                && !matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                && !((base.starts_with("COM") || base.starts_with("LPT"))
                    && base.len() == 4
                    && base.as_bytes()[3].is_ascii_digit())
        })
}
/// The files an update may replace in an installation. `installed-layout.json` is deliberately
/// absent: it is accepted in the archive but never overwritten.
fn safe_payload_name(name: &str) -> bool {
    safe_relative_name(name)
        && (matches!(
            name,
            "ridgecast.exe"
                | "ridgecast-mcp.exe"
                | "ridgecast-cli.exe"
                | "LICENSE"
                | "README.md"
                | "THIRD_PARTY_NOTICES.md"
        ) || name.starts_with("docs/"))
}
fn read_small(path: &Path, maximum: u64) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    read_bounded(file, maximum, &Default::default())
}
fn write_synced(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = std::fs::File::create(path).map_err(|error| error.to_string())?;
    file.write_all(bytes).map_err(|error| error.to_string())?;
    file.sync_all().map_err(|error| error.to_string())
}
fn copy_synced(source: &Path, destination: &Path) -> Result<(), String> {
    std::fs::copy(source, destination).map_err(|error| error.to_string())?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(destination)
        .map_err(|error| error.to_string())?
        .sync_all()
        .map_err(|error| error.to_string())
}
fn save_journal(root: &Path, journal: &ReplacementJournal) -> Result<(), String> {
    let bytes = serde_json::to_vec(journal).map_err(|error| error.to_string())?;
    crate::export_job::ExportControl::default().publish(&root.join(JOURNAL), |temporary| {
        write_synced(temporary, &bytes)
    })
}
fn file_hash(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let mut hash = Sha256::new();
    let mut chunk = [0; 64 * 1024];
    loop {
        let size = file.read(&mut chunk).map_err(|error| error.to_string())?;
        if size == 0 {
            break;
        }
        hash.update(&chunk[..size]);
    }
    Ok(hex_encode(&hash.finalize()))
}

/// Fails if any existing component of `root/relative` is a symlink or (on Windows) a
/// junction/reparse point, which could redirect an update write outside the installation.
fn check_unlinked_path(root: &Path, relative: &Path) -> Result<(), String> {
    let mut path = root.to_path_buf();
    for part in relative.components() {
        if !matches!(part, std::path::Component::Normal(_)) {
            return Err("Unsafe update destination.".into());
        }
        path.push(part);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err("Update destination contains a symbolic link.".into());
            }
            #[cfg(windows)]
            Ok(metadata)
                if {
                    use std::os::windows::fs::MetadataExt;
                    metadata.file_attributes() & 0x400 != 0
                } =>
            {
                return Err("Update destination contains a junction/reparse point.".into());
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error.to_string());
            }
            _ => {}
        }
    }
    Ok(())
}

/// Restores only entries named in the bounded transaction journal; user files are untouched.
pub fn rollback(installation: &Path) -> Result<(), String> {
    let bytes = read_small(&installation.join(JOURNAL), 1024 * 1024)?;
    let journal: ReplacementJournal =
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if journal.version != 1
        || journal.entries.len() > MAX_FILES
        || !journal.backup_directory.starts_with(".ridgecast-rollback-")
        || Path::new(&journal.backup_directory).components().count() != 1
    {
        return Err("Invalid update recovery journal.".into());
    }
    check_unlinked_path(installation, Path::new(&journal.backup_directory))?;
    let backup = installation.join(&journal.backup_directory);
    for entry in journal.entries.iter().rev() {
        if !safe_payload_name(&entry.relative) {
            return Err("Unsafe update recovery entry.".into());
        }
        check_unlinked_path(installation, Path::new(&entry.relative))?;
        check_unlinked_path(&backup, Path::new(&entry.relative))?;
        let destination = installation.join(&entry.relative);
        if entry.previous {
            let source = backup.join(&entry.relative);
            if entry.previous_sha256.as_deref() != Some(file_hash(&source)?.as_str()) {
                return Err("Rollback backup digest does not match the journal.".into());
            }
            crate::export_job::ExportControl::default()
                .publish(&destination, |temporary| copy_synced(&source, temporary))?;
        } else if destination.exists() {
            std::fs::remove_file(&destination).map_err(|error| error.to_string())?;
        }
    }
    std::fs::remove_file(installation.join(JOURNAL)).map_err(|error| error.to_string())?;
    Ok(())
}

/// Recursively lists staged payload files as forward-slash paths relative to `root`, skipping
/// the layout marker and editable tutorial, and rejecting anything outside the replaceable allowlist.
fn collect_payload(root: &Path, directory: &Path, files: &mut Vec<String>) -> Result<(), String> {
    for entry in std::fs::read_dir(directory).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        if entry
            .file_type()
            .map_err(|error| error.to_string())?
            .is_dir()
        {
            collect_payload(root, &entry.path(), files)?;
        } else {
            let relative = entry
                .path()
                .strip_prefix(root)
                .map_err(|error| error.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            if matches!(
                relative.as_str(),
                "installed-layout.json" | "example-seattlenet.yaml"
            ) {
                continue;
            }
            if !safe_payload_name(&relative) {
                return Err("Unsafe replacement payload.".into());
            }
            files.push(relative);
            if files.len() > MAX_FILES {
                return Err("Too many replacement entries.".into());
            }
        }
    }
    Ok(())
}

/// File replacement is journaled before publication, permitting recovery after interruption.
fn replace_payload(
    staged: &StagedUpdate,
    installation: &Path,
    control: &crate::export_job::ExportControl,
) -> Result<(), String> {
    if installation.join(JOURNAL).exists() {
        let previous: ReplacementJournal =
            serde_json::from_slice(&read_small(&installation.join(JOURNAL), 1024 * 1024)?)
                .map_err(|error| error.to_string())?;
        if !previous.completed
            || previous.version != 1
            || !previous
                .backup_directory
                .starts_with(".ridgecast-rollback-")
            || Path::new(&previous.backup_directory).components().count() != 1
        {
            return Err("An interrupted update requires rollback before another update.".into());
        }
        check_unlinked_path(installation, Path::new(&previous.backup_directory))?;
        let history = installation
            .join(&previous.backup_directory)
            .join("recovery-journal.json");
        if history.exists() {
            return Err("Rollback history already exists; recover the prior update first.".into());
        }
        std::fs::rename(installation.join(JOURNAL), history).map_err(|error| error.to_string())?;
    }
    let backup = tempfile::Builder::new()
        .prefix(".ridgecast-rollback-")
        .tempdir_in(installation)
        .map_err(|error| error.to_string())?
        .keep();
    let mut journal = ReplacementJournal {
        version: 1,
        backup_directory: backup
            .file_name()
            .ok_or("Missing backup directory name.")?
            .to_string_lossy()
            .into_owned(),
        completed: false,
        entries: Vec::new(),
    };
    save_journal(installation, &journal)?;
    let payload = staged.root.path().join("payload");
    let mut files = Vec::new();
    collect_payload(&payload, &payload, &mut files)?;
    files.sort();
    let outcome = (|| {
        for relative in files {
            control.check()?;
            check_unlinked_path(installation, Path::new(&relative))?;
            let destination = installation.join(&relative);
            if destination.exists() && !destination.is_file() {
                return Err(format!("Replacement destination is not a file: {relative}"));
            }
            let previous = destination.is_file();
            let previous_sha256 = if previous {
                let saved = backup.join(&relative);
                if let Some(parent) = saved.parent() {
                    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
                }
                copy_synced(&destination, &saved)?;
                Some(file_hash(&saved)?)
            } else {
                None
            };
            journal.entries.push(ReplacementEntry {
                relative: relative.clone(),
                previous,
                previous_sha256,
            });
            save_journal(installation, &journal)?;
            control.publish(&destination, |temporary| {
                copy_synced(&payload.join(&relative), temporary)
            })?;
        }
        journal.completed = true;
        save_journal(installation, &journal)
    })();
    if let Err(error) = outcome {
        return match rollback(installation) {
            Ok(()) => Err(format!("Update failed; previous files restored: {error}")),
            Err(recovery) => Err(format!(
                "Update failed: {error}. Recovery is pending: {recovery}"
            )),
        };
    }
    Ok(())
}

/// Copies the running executable to `helper`, refusing a copy whose size differs from the
/// original: the helper rewrites the installation, so a truncated copy must never be launched.
fn copy_helper(executable: &Path, helper: &Path) -> Result<(), String> {
    let copied = std::fs::copy(executable, helper).map_err(|error| error.to_string())?;
    let expected = std::fs::metadata(executable)
        .map_err(|error| error.to_string())?
        .len();
    if copied != expected {
        let _ = std::fs::remove_file(helper);
        return Err(format!(
            "The update helper copy is incomplete ({copied} of {expected} bytes)."
        ));
    }
    Ok(())
}

/// Spawn a copy of this exact desktop binary so the installed executable can be replaced.
pub fn launch_installer(staged: StagedUpdate) -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let installation = executable
        .parent()
        .ok_or("Missing installation directory.")?
        .to_path_buf();
    let helper = staged.root.path().join("ridgecast-update-helper.exe");
    copy_helper(&executable, &helper)?;
    let mut command = std::process::Command::new(&helper);
    command
        .arg("--apply-verified-update")
        .arg(&installation)
        .arg(staged.root.path());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command.spawn().map_err(|error| error.to_string())?;
    let _ = staged.root.keep();
    Ok(())
}

/// Launch recovery outside the installed executable, which Windows keeps locked while running.
pub fn launch_rollback() -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let installation = executable
        .parent()
        .ok_or("Missing installation directory.")?;
    let directory = tempfile::Builder::new()
        .prefix("ridgecast-rollback-helper-")
        .tempdir()
        .map_err(|error| error.to_string())?;
    let helper = directory.path().join("ridgecast-update-helper.exe");
    copy_helper(&executable, &helper)?;
    let mut command = std::process::Command::new(helper);
    command.arg("--rollback-verified-update").arg(installation);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command.spawn().map_err(|error| error.to_string())?;
    let _ = directory.keep();
    Ok(())
}

/// Entry point of the rollback helper process: takes the lock (recovering a stale one), waits for
/// the desktop, MCP and CLI processes to exit, then runs `rollback`. Windows only.
pub fn rollback_helper(installation: &Path) -> Result<(), String> {
    if !cfg!(windows) {
        return Err("Automatic rollback is supported only on Windows.".into());
    }
    let _lock = lock_installation(installation, true)?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let script = tempfile::Builder::new()
            .suffix(".ps1")
            .tempfile()
            .map_err(|error| error.to_string())?
            .into_temp_path();
        std::fs::write(
            &*script,
            include_str!("../packaging/windows/Wait-RidgeCastShutdown.ps1"),
        )
        .map_err(|error| error.to_string())?;
        let status = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&*script)
            .arg("-InstallationDirectory")
            .arg(installation)
            .creation_flags(0x08000000)
            .status()
            .map_err(|error| error.to_string())?;
        if !status.success() {
            return Err("Shutdown wait failed; rollback was not applied.".into());
        }
    }
    rollback(installation)?;
    Ok(())
}

/// Persistent helper outcome is read on a worker when the desktop next starts.
pub fn last_helper_status() -> Result<Option<String>, String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let path = executable
        .parent()
        .ok_or("Missing application directory")?
        .join(".ridgecast-update-status.json");
    if !path.exists() {
        return Ok(None);
    }
    let value: serde_json::Value = serde_json::from_slice(&read_small(&path, 64 * 1024)?)
        .map_err(|error| error.to_string())?;
    Ok(value["message"].as_str().map(str::to_owned))
}

/// Writes the helper's result next to the installation for `last_helper_status` to report on the
/// next launch. Best effort: a failed write is ignored.
pub fn record_helper_outcome(installation: &Path, outcome: &Result<(), String>) {
    let message = match outcome {
        Ok(()) => "Verified application update or rollback completed.".to_owned(),
        Err(error) => format!("Update/rollback helper: {error}"),
    };
    if let Ok(bytes) = serde_json::to_vec(
        &serde_json::json!({"schema_version":1,"success":outcome.is_ok(),"message":message}),
    ) {
        let _ = crate::export_job::ExportControl::default().publish(
            &installation.join(".ridgecast-update-status.json"),
            |path| write_synced(path, &bytes),
        );
    }
}

/// Helper mode is deliberately handled before GUI initialization.
///
/// Runs in the copied helper binary. Re-verifies the staged manifest, requires the installed
/// version to be older, re-stages the archive, then (holding the apply lock) waits for the app to
/// exit and replaces files. A failed wait leaves the existing files untouched.
pub fn apply_helper(installation: &Path, staging: &Path) -> Result<(), String> {
    if !cfg!(windows) {
        return Err("Automatic replacement is supported only on Windows x64.".into());
    }
    let installation = installation
        .canonicalize()
        .map_err(|error| error.to_string())?;
    // Older installations predate the CLI. The signed incoming payload
    // must contain all three executables, even on the first upgrade.
    if !installation.join("ridgecast.exe").is_file()
        || !installation.join("ridgecast-mcp.exe").is_file()
    {
        return Err("The installation directory lacks the desktop or MCP application.".into());
    }
    let bytes = read_small(&staging.join("manifest.json"), MAX_MANIFEST_BYTES)?;
    let manifest = verify_manifest(&bytes, &bundled_key()?, platform())?;
    let identity = std::process::Command::new(installation.join("ridgecast.exe"))
        .arg("--version")
        .output()
        .map_err(|error| error.to_string())?;
    if !identity.status.success() {
        return Err("Cannot read installed application version.".into());
    }
    let identity = std::str::from_utf8(&identity.stdout).map_err(|error| error.to_string())?;
    let mut words = identity.split_whitespace();
    if words.next() != Some("RidgeCast") {
        return Err("Unexpected installed application identity.".into());
    }
    let current = words
        .next()
        .ok_or("Missing installed application version.")?;
    if !is_newer(&manifest, current, true)? {
        return Err("The signed update is not newer than the installed application.".into());
    }
    // The archive is re-verified and re-unpacked here instead of trusting the earlier payload
    // directory, which sits on disk between download and apply.
    let staged = stage_archive(
        manifest,
        std::fs::File::open(staging.join("release.zip")).map_err(|error| error.to_string())?,
        &Default::default(),
    )?;
    let _lock = lock_installation(&installation, false)?;
    (|| {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let script = staging.join("wait-for-ridgecast.ps1");
            std::fs::write(
                &script,
                include_str!("../packaging/windows/Wait-RidgeCastShutdown.ps1"),
            )
            .map_err(|error| error.to_string())?;
            let status = std::process::Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(&script)
                .arg("-InstallationDirectory")
                .arg(&installation)
                .creation_flags(0x08000000)
                .status()
                .map_err(|error| error.to_string())?;
            if !status.success() {
                return Err(
                    "Desktop, MCP and CLI shutdown wait failed. Existing application files were preserved."
                        .into(),
                );
            }
        }
        replace_payload(&staged, &installation, &Default::default())
    })()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn manifest() -> ReleaseManifest {
        ReleaseManifest {
            schema_version: 1,
            version: "0.2.0".into(),
            platform: "windows-x64".into(),
            asset_name: "RidgeCast-v0.2.0-windows-x64.zip".into(),
            asset_url: format!(
                "https://github.com/{REPOSITORY}/releases/download/v0.2.0/RidgeCast-v0.2.0-windows-x64.zip"
            ),
            asset_sha256: "00".repeat(32),
            asset_bytes: 1,
            notes: "Planning corrections.".into(),
        }
    }
    fn signed(mut manifest: ReleaseManifest) -> (Vec<u8>, [u8; 32]) {
        manifest.asset_bytes = manifest.asset_bytes.max(1);
        let key = signature::Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let public = key.public_key().as_ref().try_into().unwrap();
        let bytes = serde_json::to_vec(&manifest).unwrap();
        let envelope = SignedManifest {
            key_id: key_id(&public),
            manifest,
            signature_hex: hex_encode(key.sign(&bytes).as_ref()),
        };
        (serde_json::to_vec(&envelope).unwrap(), public)
    }
    #[test]
    fn authenticated_manifest_rejects_tampering_wrong_key_platform_and_oversize() {
        let (bytes, key) = signed(manifest());
        assert_eq!(
            verify_manifest(&bytes, &key, "windows-x64").unwrap(),
            manifest()
        );
        assert!(verify_manifest(&bytes, &[8; 32], "windows-x64").is_err());
        assert!(verify_manifest(&bytes, &key, "linux-x64").is_err());
        let changed = String::from_utf8(bytes.clone())
            .unwrap()
            .replace("Planning corrections.", "Changed notes.");
        assert!(verify_manifest(changed.as_bytes(), &key, "windows-x64").is_err());
        assert!(
            verify_manifest(
                &vec![b' '; MAX_MANIFEST_BYTES as usize + 1],
                &key,
                "windows-x64"
            )
            .is_err()
        );
    }
    #[test]
    fn fake_feeds_select_semantic_versions_and_reject_untrusted_urls() {
        let release = |version: &str, draft: bool, prerelease: bool| {
            serde_json::json!({
            "draft":draft,"prerelease":prerelease,"tag_name":format!("v{version}"),"assets":[{
                "name":MANIFEST_ASSET,"browser_download_url":format!("https://github.com/{REPOSITORY}/releases/download/v{version}/{MANIFEST_ASSET}")}]})
        };
        let feed = serde_json::to_vec(&vec![
            release("0.1.0", false, false),
            release("0.3.0-beta.1", false, true),
            release("9.0.0", true, false),
        ])
        .unwrap();
        assert_eq!(
            select_manifest_asset(&feed, true).unwrap().1,
            "v0.3.0-beta.1"
        );
        assert!(
            select_manifest_asset(
                &serde_json::to_vec(&release("0.3.0-beta.1", false, true)).unwrap(),
                false
            )
            .is_err()
        );
        let mut bad = release("0.2.0", false, false);
        bad["assets"][0]["browser_download_url"] =
            serde_json::json!("https://example.com/update.json");
        assert!(select_manifest_asset(&serde_json::to_vec(&bad).unwrap(), false).is_err());
        assert!(select_manifest_asset(b"not JSON", false).is_err());
        assert!(select_manifest_asset(b"[]", true).is_err());
    }
    #[test]
    fn version_policy_and_offline_cancellation_are_explicit() {
        let m = manifest();
        assert!(is_newer(&m, "0.1.0", false).unwrap());
        assert!(!is_newer(&m, "0.2.0", false).unwrap());
        let mut prerelease = m;
        prerelease.version = "0.3.0-beta.1".into();
        assert!(!is_newer(&prerelease, "0.2.0", false).unwrap());
        assert!(is_newer(&prerelease, "0.2.0", true).unwrap());
        let request = UpdateRequest::new(true, false, Default::default());
        assert!(discover(&request).unwrap_err().contains("Offline"));
        let control = crate::export_job::ExportControl::default();
        control.cancel();
        assert!(read_bounded(std::io::Cursor::new(b"anything"), 100, &control).is_err());
    }

    #[test]
    fn discovery_refuses_manifest_dispatch_after_going_offline() {
        use crate::engine::download_tracker::{TestOfflineScope, set_offline};
        let _scope = TestOfflineScope::new();
        set_offline(false);
        let request = UpdateRequest::new(false, false, Default::default());
        let mut calls = 0;
        let error = discover_with(&request, &[0; 32], |url, _| {
            calls += 1;
            assert!(url.ends_with("/latest"));
            set_offline(true);
            Ok(serde_json::to_vec(&serde_json::json!({
                "tag_name": "v0.2.0",
                "draft": false,
                "prerelease": false,
                "assets": [{
                    "name": MANIFEST_ASSET,
                    "browser_download_url": format!("https://github.com/{REPOSITORY}/releases/download/v0.2.0/{MANIFEST_ASSET}"),
                }],
            })).unwrap())
        }).unwrap_err();
        assert!(error.contains("Offline"), "{error}");
        assert_eq!(calls, 1);
    }
    #[test]
    fn corrupted_or_incomplete_archive_cannot_be_staged() {
        let mut m = manifest();
        let bytes = b"untrusted";
        m.asset_bytes = bytes.len() as u64;
        assert!(stage_archive(m.clone(), &bytes[..], &Default::default()).is_err());
        m.asset_sha256 = hex_encode(&Sha256::digest(bytes));
        assert!(stage_archive(m, &bytes[..], &Default::default()).is_err());
    }
    fn archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, bytes) in entries {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }
    fn fixture() -> StagedUpdate {
        let bytes = archive(&[
            ("RidgeCast/ridgecast.exe", b"new desktop"),
            ("RidgeCast/ridgecast-mcp.exe", b"new MCP"),
            ("RidgeCast/ridgecast-cli.exe", b"new CLI"),
            ("RidgeCast/example-seattlenet.yaml", b"tutorial"),
            ("RidgeCast/LICENSE", b"license"),
            ("RidgeCast/README.md", b"guide"),
            ("RidgeCast/docs/README.md", b"docs"),
        ]);
        let mut m = manifest();
        m.asset_bytes = bytes.len() as u64;
        m.asset_sha256 = hex_encode(&Sha256::digest(&bytes));
        stage_archive(m, std::io::Cursor::new(bytes), &Default::default()).unwrap()
    }
    #[test]
    fn archive_traversal_duplicate_paths_and_missing_inventory_are_rejected() {
        for entries in [
            vec![("RidgeCast/../outside.exe", &b"escape"[..])],
            vec![("RidgeCast/docs/AUX.md", &b"reserved device"[..])],
            vec![("RidgeCast/docs/guide.md. ", &b"alias"[..])],
            vec![
                ("RidgeCast/docs/A.md", &b"first"[..]),
                ("RidgeCast/docs/a.md", &b"second"[..]),
            ],
            vec![("RidgeCast/ridgecast.exe", &b"desktop only"[..])],
        ] {
            let bytes = archive(&entries);
            let mut m = manifest();
            m.asset_bytes = bytes.len() as u64;
            m.asset_sha256 = hex_encode(&Sha256::digest(&bytes));
            assert!(stage_archive(m, std::io::Cursor::new(bytes), &Default::default()).is_err());
        }
    }
    #[test]
    fn rollback_of_first_cli_install_keeps_legacy_inventory() {
        let installed = tempfile::tempdir().unwrap();
        for name in ["ridgecast.exe", "ridgecast-mcp.exe"] {
            std::fs::write(installed.path().join(name), b"legacy").unwrap();
        }
        replace_payload(&fixture(), installed.path(), &Default::default()).unwrap();
        assert!(installed.path().join("ridgecast-cli.exe").is_file());
        rollback(installed.path()).unwrap();
        assert!(!installed.path().join("ridgecast-cli.exe").exists());
        assert_eq!(
            std::fs::read(installed.path().join("ridgecast-mcp.exe")).unwrap(),
            b"legacy"
        );
    }
    #[test]
    fn update_and_rollback_preserve_user_data_and_both_executables() {
        let installed = tempfile::tempdir().unwrap();
        for (name, bytes) in [
            ("ridgecast.exe", &b"old desktop"[..]),
            ("ridgecast-mcp.exe", &b"old MCP"[..]),
            ("ridgecast-cli.exe", &b"old CLI"[..]),
            ("example-seattlenet.yaml", &b"personal edits"[..]),
            ("network.yaml", &b"user network"[..]),
            ("preferences.json", &b"user preferences"[..]),
        ] {
            std::fs::write(installed.path().join(name), bytes).unwrap();
        }
        let staged = fixture();
        replace_payload(&staged, installed.path(), &Default::default()).unwrap();
        assert_eq!(
            std::fs::read(installed.path().join("ridgecast.exe")).unwrap(),
            b"new desktop"
        );
        assert_eq!(
            std::fs::read(installed.path().join("ridgecast-mcp.exe")).unwrap(),
            b"new MCP"
        );
        assert_eq!(
            std::fs::read(installed.path().join("ridgecast-cli.exe")).unwrap(),
            b"new CLI"
        );
        assert_eq!(
            std::fs::read(installed.path().join("example-seattlenet.yaml")).unwrap(),
            b"personal edits"
        );
        rollback(installed.path()).unwrap();
        assert_eq!(
            std::fs::read(installed.path().join("ridgecast-cli.exe")).unwrap(),
            b"old CLI"
        );
        assert_eq!(
            std::fs::read(installed.path().join("ridgecast.exe")).unwrap(),
            b"old desktop"
        );
        assert_eq!(
            std::fs::read(installed.path().join("ridgecast-mcp.exe")).unwrap(),
            b"old MCP"
        );
        assert_eq!(
            std::fs::read(installed.path().join("network.yaml")).unwrap(),
            b"user network"
        );
        assert_eq!(
            std::fs::read(installed.path().join("preferences.json")).unwrap(),
            b"user preferences"
        );
        assert!(!installed.path().join("docs/README.md").exists());
    }
    #[cfg(windows)]
    #[test]
    fn exclusive_lock_rejects_concurrent_apply_and_recovers_interrupted_owner() {
        let installed = tempfile::tempdir().unwrap();
        let first = lock_installation(installed.path(), false).unwrap();
        assert!(lock_installation(installed.path(), false).is_err());
        assert!(lock_installation(installed.path(), true).is_err());
        drop(first);
        std::fs::write(
            installed.path().join(APPLY_LOCK),
            br#"{"process_id":2147483647}"#,
        )
        .unwrap();
        let recovered = lock_installation(installed.path(), true).unwrap();
        assert!(installed.path().join(APPLY_LOCK).exists());
        drop(recovered);
        assert!(!installed.path().join(APPLY_LOCK).exists());
    }
    #[test]
    fn mid_replacement_failure_restores_previously_published_files() {
        let installed = tempfile::tempdir().unwrap();
        std::fs::write(installed.path().join("LICENSE"), b"previous license").unwrap();
        std::fs::write(installed.path().join("docs"), b"blocking existing file").unwrap();
        assert!(
            replace_payload(&fixture(), installed.path(), &Default::default())
                .unwrap_err()
                .contains("restored")
        );
        assert_eq!(
            std::fs::read(installed.path().join("LICENSE")).unwrap(),
            b"previous license"
        );
        assert_eq!(
            std::fs::read(installed.path().join("docs")).unwrap(),
            b"blocking existing file"
        );
        assert!(!installed.path().join("README.md").exists());
        assert!(!installed.path().join(JOURNAL).exists());
    }
}
