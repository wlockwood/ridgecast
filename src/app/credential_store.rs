//! Application credentials in the current user's OS store, scoped by feature and origin.

use zeroize::Zeroizing;

#[derive(Clone, Copy)]
pub(super) enum Store {
    Sink,
    Publisher,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StoreError {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    Missing,
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    Read,
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    Write,
    #[cfg(not(any(windows, target_os = "linux")))]
    Unsupported,
    #[cfg(target_os = "linux")]
    MissingHelper,
}

impl Store {
    pub(super) fn save(self, origin: &str, token: &str) -> Result<(), StoreError> {
        platform::save(self, origin, token)
    }

    pub(super) fn load(self, origin: &str) -> Result<Zeroizing<String>, StoreError> {
        platform::load(self, origin)
    }
}

#[cfg(windows)]
mod platform {
    use std::ptr::{NonNull, null_mut};

    use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
    use windows_sys::Win32::Security::Credentials::{
        CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
        CredFree, CredReadW, CredWriteW,
    };

    use super::{Store, StoreError, Zeroizing};

    fn target(store: Store, origin: &str) -> Vec<u16> {
        let feature = match store {
            Store::Sink => "Sink",
            Store::Publisher => "OnlinePublisher",
        };
        format!("RidgeCast:{feature}:{origin}")
            .encode_utf16()
            .chain([0])
            .collect()
    }

    pub(super) fn save(store: Store, origin: &str, token: &str) -> Result<(), StoreError> {
        let mut target = target(store, origin);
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
            return Err(StoreError::Write);
        }
        Ok(())
    }

    pub(super) fn load(store: Store, origin: &str) -> Result<Zeroizing<String>, StoreError> {
        let mut record = null_mut();
        let target = target(store, origin);
        // CredReadW fills a system-allocated record owned by the caller.
        if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut record) } == 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
                return Err(StoreError::Missing);
            }
            return Err(StoreError::Read);
        }
        let record = NonNull::new(record).ok_or(StoreError::Read)?;
        // SAFETY: the record and its blob stay valid until CredFree below.
        let token = unsafe {
            let fields = record.as_ref();
            if fields.CredentialBlob.is_null()
                || !(1..=CRED_MAX_CREDENTIAL_BLOB_SIZE).contains(&fields.CredentialBlobSize)
            {
                Err(StoreError::Read)
            } else {
                let blob = std::slice::from_raw_parts(
                    fields.CredentialBlob,
                    fields.CredentialBlobSize as usize,
                );
                std::str::from_utf8(blob)
                    .map(|value| Zeroizing::new(value.to_owned()))
                    .map_err(|_| StoreError::Read)
            }
        };
        // SAFETY: CredReadW returned this allocation and it is no longer borrowed.
        unsafe { CredFree(record.as_ptr().cast()) };
        token
    }

    #[cfg(test)]
    #[test]
    #[ignore = "requires a Windows user session with access to Credential Manager"]
    fn publisher_token_round_trips_through_windows_credential_manager() {
        use windows_sys::Win32::Security::Credentials::CredDeleteW;

        const PROBE_ORIGIN: &str = "RIDGECAST_TEST_WINDOWS_PUBLISHER_ORIGIN";
        let token = "12".repeat(32);
        if let Ok(origin) = std::env::var(PROBE_ORIGIN) {
            let without_port = origin.strip_suffix(":8443").unwrap();
            assert!(matches!(
                Store::Sink.load(&origin),
                Err(StoreError::Missing)
            ));
            assert!(matches!(
                Store::Publisher.load(without_port),
                Err(StoreError::Missing)
            ));
            assert_eq!(Store::Publisher.load(&origin).unwrap().as_str(), token);
            return;
        }

        struct TestRecord(Vec<u16>);
        impl Drop for TestRecord {
            fn drop(&mut self) {
                // The target string stays valid for the duration of the call.
                unsafe { CredDeleteW(self.0.as_ptr(), CRED_TYPE_GENERIC, 0) };
            }
        }

        let synthetic_id = crate::app::online_api::new_request_id().unwrap();
        let origin = format!("https://publisher-check-{synthetic_id}.example.test:8443");
        let _cleanup = TestRecord(target(Store::Publisher, &origin));
        Store::Publisher.save(&origin, &token).unwrap();

        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::credential_store::platform::publisher_token_round_trips_through_windows_credential_manager",
                "--ignored",
            ])
            .env(PROBE_ORIGIN, origin)
            .output()
            .unwrap();
        let report = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && report.contains("1 passed"),
            "{report}"
        );
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    use super::{Store, StoreError, Zeroizing};

    fn helper_error(error: std::io::Error, fallback: StoreError) -> StoreError {
        if error.kind() == std::io::ErrorKind::NotFound {
            StoreError::MissingHelper
        } else {
            fallback
        }
    }

    fn attribute(store: Store) -> &'static str {
        match store {
            Store::Sink => "sink-origin",
            Store::Publisher => "publisher-origin",
        }
    }

    pub(super) fn save(store: Store, origin: &str, token: &str) -> Result<(), StoreError> {
        let label = match store {
            Store::Sink => "--label=RidgeCast Sink create token",
            Store::Publisher => "--label=RidgeCast online network publisher token",
        };
        let mut helper = Command::new("secret-tool")
            .args([
                "store",
                label,
                "application",
                "RidgeCast",
                attribute(store),
                origin,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| helper_error(error, StoreError::Write))?;
        // The token goes through a pipe and never appears in the command line.
        let sent = helper
            .stdin
            .take()
            .is_some_and(|mut input| input.write_all(token.as_bytes()).is_ok());
        let success = helper.wait().is_ok_and(|status| status.success());
        if sent && success {
            Ok(())
        } else {
            Err(StoreError::Write)
        }
    }

    pub(super) fn load(store: Store, origin: &str) -> Result<Zeroizing<String>, StoreError> {
        let output = Command::new("secret-tool")
            .args([
                "lookup",
                "application",
                "RidgeCast",
                attribute(store),
                origin,
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|error| helper_error(error, StoreError::Read))?;
        let bytes = Zeroizing::new(output.stdout);
        if !output.status.success() || bytes.is_empty() {
            return Err(StoreError::Missing);
        }
        std::str::from_utf8(&bytes)
            .map(|value| Zeroizing::new(value.trim_end_matches(['\r', '\n']).to_owned()))
            .map_err(|_| StoreError::Read)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use security_framework::passwords::{get_generic_password, set_generic_password};

    use super::{Store, StoreError, Zeroizing};

    const SERVICE: &str = "RidgeCast Online Publisher";
    const ITEM_NOT_FOUND: i32 = -25300; // errSecItemNotFound in Security.framework.

    pub(super) fn save(store: Store, origin: &str, token: &str) -> Result<(), StoreError> {
        if matches!(store, Store::Sink) {
            return Err(StoreError::Unsupported);
        }
        set_generic_password(SERVICE, origin, token.as_bytes()).map_err(|_| StoreError::Write)
    }

    pub(super) fn load(store: Store, origin: &str) -> Result<Zeroizing<String>, StoreError> {
        if matches!(store, Store::Sink) {
            return Err(StoreError::Unsupported);
        }
        let bytes = Zeroizing::new(get_generic_password(SERVICE, origin).map_err(|error| {
            if error.code() == ITEM_NOT_FOUND {
                StoreError::Missing
            } else {
                StoreError::Read
            }
        })?);
        std::str::from_utf8(&bytes)
            .map(|value| Zeroizing::new(value.to_owned()))
            .map_err(|_| StoreError::Read)
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod platform {
    use super::{Store, StoreError, Zeroizing};

    pub(super) fn save(_store: Store, _origin: &str, _token: &str) -> Result<(), StoreError> {
        Err(StoreError::Unsupported)
    }

    pub(super) fn load(_store: Store, _origin: &str) -> Result<Zeroizing<String>, StoreError> {
        Err(StoreError::Unsupported)
    }
}
