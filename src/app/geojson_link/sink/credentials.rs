//! Secrets live in the current user's credential store, keyed by Sink origin.

use zeroize::Zeroizing;

const NO_TOKEN: &str =
    "Save a Sink Application Links create token for this server in Short-link settings.";
const READ_FAILED: &str = "Could not read the create token from the OS credential store.";
const SAVE_FAILED: &str = "Could not save the create token in the OS credential store.";

#[cfg(windows)]
pub(super) use platform::{load, save};
#[cfg(windows)]
mod platform {
    use std::ptr::{NonNull, null_mut};

    use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
    use windows_sys::Win32::Security::Credentials::{
        CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
        CredFree, CredReadW, CredWriteW,
    };

    use super::{NO_TOKEN, READ_FAILED, SAVE_FAILED, Zeroizing};

    fn target(origin: &str) -> Vec<u16> {
        format!("RidgeCast:Sink:{origin}")
            .encode_utf16()
            .chain([0])
            .collect()
    }

    pub(in super::super) fn save(origin: &str, token: &str) -> Result<(), String> {
        let mut target = target(origin);
        let mut bytes = Zeroizing::new(token.as_bytes().to_vec());
        let record = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            CredentialBlobSize: bytes.len() as u32,
            CredentialBlob: bytes.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        // The UTF-16 target and token blob live through the synchronous call.
        if unsafe { CredWriteW(&record, 0) } == 0 {
            return Err(SAVE_FAILED.into());
        }
        Ok(())
    }

    pub(in super::super) fn load(origin: &str) -> Result<Zeroizing<String>, String> {
        let mut record = null_mut();
        let target = target(origin);
        // CredReadW fills a system-allocated record owned by the caller.
        if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut record) } == 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
                return Err(NO_TOKEN.into());
            }
            return Err(READ_FAILED.into());
        }
        let record = NonNull::new(record).ok_or(READ_FAILED)?;
        // SAFETY: the record and its blob stay valid until CredFree below.
        let token = unsafe {
            let fields = record.as_ref();
            if fields.CredentialBlob.is_null()
                || !(1..=CRED_MAX_CREDENTIAL_BLOB_SIZE).contains(&fields.CredentialBlobSize)
            {
                Err(READ_FAILED.into())
            } else {
                let blob = std::slice::from_raw_parts(
                    fields.CredentialBlob,
                    fields.CredentialBlobSize as usize,
                );
                std::str::from_utf8(blob)
                    .map(|value| Zeroizing::new(value.to_owned()))
                    .map_err(|_| READ_FAILED.into())
            }
        };
        // SAFETY: CredReadW returned this allocation and it is no longer borrowed.
        unsafe { CredFree(record.as_ptr().cast()) };
        token
    }
}

#[cfg(target_os = "linux")]
pub(super) use platform::{load, save};
#[cfg(target_os = "linux")]
mod platform {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    use super::{NO_TOKEN, READ_FAILED, SAVE_FAILED, Zeroizing};

    const MISSING_HELPER: &str =
        "Install secret-tool and unlock your desktop keyring to use a Sink create token.";

    fn helper_error(error: std::io::Error, fallback: &str) -> String {
        if error.kind() == std::io::ErrorKind::NotFound {
            MISSING_HELPER.into()
        } else {
            fallback.into()
        }
    }

    pub(in super::super) fn save(origin: &str, token: &str) -> Result<(), String> {
        let mut helper = Command::new("secret-tool")
            .args([
                "store",
                "--label=RidgeCast Sink create token",
                "application",
                "RidgeCast",
                "sink-origin",
                origin,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| helper_error(error, SAVE_FAILED))?;
        // The token goes through a pipe and never appears in the command line.
        let sent = helper
            .stdin
            .take()
            .is_some_and(|mut input| input.write_all(token.as_bytes()).is_ok());
        let success = helper.wait().is_ok_and(|status| status.success());
        if sent && success {
            Ok(())
        } else {
            Err(SAVE_FAILED.into())
        }
    }

    pub(in super::super) fn load(origin: &str) -> Result<Zeroizing<String>, String> {
        let output = Command::new("secret-tool")
            .args(["lookup", "application", "RidgeCast", "sink-origin", origin])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|error| helper_error(error, READ_FAILED))?;
        let bytes = Zeroizing::new(output.stdout);
        if !output.status.success() || bytes.is_empty() {
            return Err(NO_TOKEN.into());
        }
        std::str::from_utf8(&bytes)
            .map(|value| Zeroizing::new(value.trim_end_matches(['\r', '\n']).to_owned()))
            .map_err(|_| READ_FAILED.into())
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
const UNSUPPORTED: &str =
    "RidgeCast short links require Windows Credential Manager or a Linux Secret Service keyring.";

#[cfg(not(any(windows, target_os = "linux")))]
pub(super) fn save(_origin: &str, _token: &str) -> Result<(), String> {
    Err(UNSUPPORTED.into())
}

#[cfg(not(any(windows, target_os = "linux")))]
pub(super) fn load(_origin: &str) -> Result<Zeroizing<String>, String> {
    Err(UNSUPPORTED.into())
}
