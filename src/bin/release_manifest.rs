//! Offline release signing utility. Private keys are supplied by the operator.
use std::io::Read;
/// Reads at most `limit` bytes; one extra byte is read so an oversize file is rejected, not truncated.
fn bounded(path: &std::path::Path, limit: u64) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > limit {
        return Err("Signing input exceeds its size limit.".into());
    }
    Ok(bytes)
}
fn run() -> Result<(), String> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [manifest, key, expected_public, output] = args.as_slice() else {
        return Err("Usage: ridgecast-release-manifest MANIFEST.json PRIVATE-KEY.pk8 PUBLIC-KEY-HEX OUTPUT.json".into());
    };
    let manifest: ridgecast::update::ReleaseManifest = serde_json::from_slice(&bounded(
        std::path::Path::new(manifest),
        ridgecast::update::MAX_MANIFEST_BYTES,
    )?)
    .map_err(|error| error.to_string())?;
    let private = bounded(std::path::Path::new(key), 16 * 1024)?;
    // Sign, then refuse to publish unless the result verifies against the pinned public key, so a
    // wrong private key can never produce a manifest the shipped client would reject.
    let signed = ridgecast::update::sign_manifest(manifest, &private)?;
    let expected = ridgecast::update::hex_decode::<32>(
        expected_public
            .to_str()
            .ok_or("Public key must be hexadecimal ASCII.")?,
    )?;
    if signed.key_id != ridgecast::update::key_id(&expected) {
        return Err("Private signing key does not match the pinned public key.".into());
    }
    let bytes = serde_json::to_vec_pretty(&signed).map_err(|error| error.to_string())?;
    // `sign_manifest` also validates against windows-x64, the only platform released today.
    ridgecast::update::verify_manifest(&bytes, &expected, ridgecast::update::RELEASE_PLATFORM)?;
    ridgecast::export_job::ExportControl::default()
        .publish(std::path::Path::new(output), |temporary| {
            std::fs::write(temporary, &bytes).map_err(|error| error.to_string())
        })?;
    println!(
        "Signed release manifest verified with key ID {}",
        signed.key_id
    );
    Ok(())
}
fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1)
    }
}
