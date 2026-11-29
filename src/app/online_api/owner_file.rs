//! Private credentials for a single online network.

use super::{
    ADMIN_TOKEN_PREFIX, OnlineClient, OnlineError, SharedData, deserialize_token, origin_text,
    parse_origin, valid_admin_token, valid_label, valid_uuid,
};
use crate::network_file::{ONLINE_ADMIN_EXTENSION, is_online_admin_path};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize, Serializer};
use std::fmt::{self, Write as _};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use zeroize::Zeroizing;

const MAX_FILE_BYTES: u64 = super::MAX_REQUEST_BYTES + 4096;
const VERSION: u8 = 1;
// The state is a single byte so updating it never replaces the credential file.
const PENDING: &str = "p";
const ACTIVE: &str = "a";
const UNPUBLISHED: &str = "u";

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record<'a> {
    version: u8,
    origin: String,
    id: String,
    title: String,
    #[serde(
        deserialize_with = "deserialize_token",
        serialize_with = "serialize_token"
    )]
    admin_token: Zeroizing<String>,
    creation_state: &'a str,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    initial_sites: Option<Arc<SharedData>>,
}

pub(super) fn serialize_token<S: Serializer>(
    token: &Zeroizing<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(token)
}

#[derive(Clone)]
pub(crate) struct OwnerFile(Record<'static>);

impl fmt::Debug for OwnerFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnerFile").finish_non_exhaustive()
    }
}

impl OwnerFile {
    pub(crate) const EXTENSION: &str = ONLINE_ADMIN_EXTENSION;

    pub(crate) fn recognizes_path(path: &Path) -> bool {
        is_online_admin_path(path)
    }

    pub(crate) fn new(origin: &str, title: &str) -> Result<Self, OnlineError> {
        let origin = origin_text(&parse_origin(origin)?).to_owned();
        let title = title.trim();
        if !valid_label(title) {
            return Err(OnlineError::InvalidProfile(
                "Enter a network title of 1 to 256 characters.".into(),
            ));
        }
        let random = SystemRandom::new();
        let mut id = [0u8; 16];
        let mut secret = Zeroizing::new([0u8; 32]);
        random
            .fill(&mut id)
            .map_err(|_| OnlineError::InvalidInput)?;
        random
            .fill(secret.as_mut())
            .map_err(|_| OnlineError::InvalidInput)?;
        id[6] = (id[6] & 0x0f) | 0x40;
        id[8] = (id[8] & 0x3f) | 0x80;
        let mut id_string = String::with_capacity(36);
        for (index, byte) in id.into_iter().enumerate() {
            if matches!(index, 4 | 6 | 8 | 10) {
                id_string.push('-');
            }
            write!(id_string, "{byte:02x}").expect("writing to String cannot fail");
        }
        let mut admin_token = Zeroizing::new(String::with_capacity(ADMIN_TOKEN_PREFIX.len() + 64));
        admin_token.push_str(ADMIN_TOKEN_PREFIX);
        for byte in secret.iter() {
            write!(admin_token, "{byte:02x}").expect("writing to String cannot fail");
        }
        Ok(Self(Record {
            version: VERSION,
            origin,
            id: id_string,
            title: title.to_owned(),
            admin_token,
            creation_state: PENDING,
            initial_sites: None,
        }))
    }

    pub(crate) fn with_initial_sites(mut self, sites: SharedData) -> Result<Self, OnlineError> {
        OnlineClient::prepare_publication(self.title(), &sites)?;
        self.0.initial_sites = Some(Arc::new(sites));
        Ok(self)
    }

    pub(crate) fn initial_sites(&self) -> Option<&SharedData> {
        self.0.initial_sites.as_deref()
    }

    pub(crate) fn origin(&self) -> &str {
        &self.0.origin
    }

    pub(crate) fn id(&self) -> &str {
        &self.0.id
    }

    pub(crate) fn title(&self) -> &str {
        &self.0.title
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.0.creation_state == PENDING
    }

    pub(crate) fn is_unpublished(&self) -> bool {
        self.0.creation_state == UNPUBLISHED
    }

    pub(super) fn admin_token(&self) -> &str {
        &self.0.admin_token
    }

    pub(crate) fn matches(&self, other: &Self) -> bool {
        self.0.creation_state == other.0.creation_state && self.same_details(other)
    }

    pub(crate) fn same_details(&self, other: &Self) -> bool {
        self.origin() == other.origin()
            && self.id() == other.id()
            && self.title() == other.title()
            && self.admin_token() == other.admin_token()
            && self.0.initial_sites == other.0.initial_sites
    }

    pub(crate) fn load(path: &Path) -> Result<Self, OnlineError> {
        let mut file = Self::open(path, false)?;
        file.try_lock_shared()
            .map_err(|_| OnlineError::OwnerFileUnavailable)?;
        Self::read(&mut file).map(|(record, _)| record)
    }

    pub(crate) fn write_new(&self, path: &Path) -> Result<(), OnlineError> {
        if !Self::recognizes_path(path) || !self.is_pending() {
            return Err(OnlineError::InvalidOwnerFile);
        }
        let parent = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent = parent
            .canonicalize()
            .map_err(|_| OnlineError::OwnerFileUnavailable)?;
        let filename = path.file_name().ok_or(OnlineError::InvalidOwnerFile)?;
        let destination = parent.join(filename);
        let mut temporary = tempfile::NamedTempFile::new_in(&parent)
            .map_err(|_| OnlineError::OwnerFileUnavailable)?;
        serde_json::to_writer(temporary.as_file_mut(), &self.0)
            .map_err(|_| OnlineError::OwnerFileUnavailable)?;
        temporary
            .as_file()
            .sync_all()
            .map_err(|_| OnlineError::OwnerFileUnavailable)?;
        persist_private_file(temporary.into_temp_path(), &destination, &parent, false).map_err(
            |error| {
                if error.kind() == ErrorKind::AlreadyExists {
                    OnlineError::OwnerFileExists
                } else {
                    OnlineError::OwnerFileUnavailable
                }
            },
        )?;
        Ok(())
    }

    pub(crate) fn mark_active(&mut self, path: &Path) -> Result<(), OnlineError> {
        self.mark_creation(path, ACTIVE)
    }

    pub(crate) fn mark_unpublished(&mut self, path: &Path) -> Result<(), OnlineError> {
        self.mark_creation(path, UNPUBLISHED)
    }

    fn mark_creation(&mut self, path: &Path, state: &'static str) -> Result<(), OnlineError> {
        let mut file = Self::open(path, true)?;
        file.try_lock()
            .map_err(|_| OnlineError::OwnerFileUnavailable)?;
        let (saved, state_offset) = Self::read(&mut file)?;
        if !self.same_details(&saved) || (!saved.is_pending() && saved.0.creation_state != state) {
            return Err(OnlineError::OwnerFileChanged);
        }
        if saved.is_pending() {
            // Update the one-byte state through the validated file handle. A
            // rename of a different file onto this path cannot be overwritten.
            file.seek(SeekFrom::Start(state_offset))
                .and_then(|_| file.write_all(state.as_bytes()))
                .and_then(|_| file.sync_all())
                .map_err(|_| OnlineError::OwnerFileUnavailable)?;
        }
        self.0.creation_state = state;
        Ok(())
    }

    fn open(path: &Path, write: bool) -> Result<File, OnlineError> {
        if !Self::recognizes_path(path) {
            return Err(OnlineError::InvalidOwnerFile);
        }
        if !path.metadata().is_ok_and(|metadata| metadata.is_file()) {
            return Err(OnlineError::OwnerFileUnavailable);
        }
        OpenOptions::new()
            .read(true)
            .write(write)
            .open(path)
            .map_err(|_| OnlineError::OwnerFileUnavailable)
    }

    pub(super) fn read(file: &mut File) -> Result<(Self, u64), OnlineError> {
        let mut bytes = Zeroizing::new(Vec::with_capacity(4096));
        file.take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| OnlineError::OwnerFileUnavailable)?;
        if bytes.len() as u64 > MAX_FILE_BYTES
            || bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{')
        {
            return Err(OnlineError::InvalidOwnerFile);
        }
        let record: Record<'_> =
            serde_json::from_slice(&bytes).map_err(|_| OnlineError::InvalidOwnerFile)?;
        let origin = parse_origin(&record.origin).map_err(|_| OnlineError::InvalidOwnerFile)?;
        if record.version != VERSION
            || record.origin != origin_text(&origin)
            || !valid_uuid(&record.id)
            || !valid_admin_token(&record.admin_token)
            || !valid_label(&record.title)
        {
            return Err(OnlineError::InvalidOwnerFile);
        }
        let creation_state = match record.creation_state {
            PENDING => PENDING,
            ACTIVE => ACTIVE,
            UNPUBLISHED => UNPUBLISHED,
            _ => return Err(OnlineError::InvalidOwnerFile),
        };
        if let Some(initial_sites) = &record.initial_sites {
            OnlineClient::prepare_publication(&record.title, initial_sites)
                .map_err(|_| OnlineError::InvalidOwnerFile)?;
        } else if bytes.len() > 4096 {
            return Err(OnlineError::InvalidOwnerFile);
        }
        // Serde borrows the state from the JSON input without interpreting any
        // escapes. Keep its exact byte position for the in-place state update.
        let state_offset = (record.creation_state.as_ptr().addr() - bytes.as_ptr().addr()) as u64;
        Ok((
            Self(Record {
                creation_state,
                ..record
            }),
            state_offset,
        ))
    }
}

#[cfg(not(windows))]
pub(super) fn persist_private_file(
    temporary: tempfile::TempPath,
    destination: &Path,
    parent: &Path,
    replace: bool,
) -> io::Result<()> {
    let directory = File::open(parent)?;
    if replace {
        temporary.persist(destination)
    } else {
        temporary.persist_noclobber(destination)
    }
    .map_err(|error| error.error)?;
    directory.sync_all()
}

#[cfg(windows)]
pub(super) fn persist_private_file(
    mut temporary: tempfile::TempPath,
    destination: &Path,
    _: &Path,
    replace: bool,
) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_NORMAL, MOVEFILE_WRITE_THROUGH, MoveFileExW, SetFileAttributesW,
    };

    fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
        let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(ErrorKind::InvalidInput.into());
        }
        wide.push(0);
        Ok(wide)
    }

    let source = wide_path(&temporary)?;
    // SAFETY: the path is nul-terminated and remains alive through the call.
    if unsafe { SetFileAttributesW(source.as_ptr(), FILE_ATTRIBUTE_NORMAL) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if replace {
        // The destination stays locked during replacement. Windows' classic
        // MoveFileExW rejects an open destination. std::fs::rename falls back
        // to the Windows rename mode that allows this through DELETE sharing.
        let written = OpenOptions::new().write(true).open(&temporary)?;
        std::fs::rename(&temporary, destination)?;
        temporary.disable_cleanup(true);
        written.sync_all()?;
    } else {
        let destination = wide_path(destination)?;
        // SAFETY: both nul-terminated paths remain alive through the call.
        if unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        temporary.disable_cleanup(true);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_sites_survive_creation_state_changes() {
        let mut mesh = crate::graph::routing::MeshNetwork::new();
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 1,
            name: "Ridge site".into(),
            lat: 45.0,
            lon: -122.0,
            ..Default::default()
        });
        let data = SharedData::capture_for_publication(&mesh.to_state()).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("initial.ridgecast-online");
        let mut file = OwnerFile::new("https://mesh.example.test", "New network")
            .unwrap()
            .with_initial_sites(data)
            .unwrap();
        file.write_new(&path).unwrap();
        assert!(file.matches(&OwnerFile::load(&path).unwrap()));
        file.mark_active(&path).unwrap();
        let reopened = OwnerFile::load(&path).unwrap();
        assert!(file.matches(&reopened));
        assert_eq!(
            reopened.initial_sites().unwrap().nodes[0].name,
            "Ridge site"
        );
    }

    const ID: &str = "b26a49db-2f78-46f1-af92-822b530a421a";
    const TOKEN: &str = "rcadm_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn pending_record() -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "origin": "https://example.org",
            "id": ID,
            "admin_token": TOKEN,
            "title": "Sites",
            "creation_state": "p"
        })
    }

    #[test]
    fn private_records_are_bounded_strict_and_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sites.RIDGECAST-ONLINE");
        assert!(OwnerFile::recognizes_path(&path));
        let record = pending_record();
        let bytes = serde_json::to_vec_pretty(&record).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let owner = OwnerFile::load(&path).unwrap();
        assert_eq!(owner.origin(), "https://example.org");
        assert_eq!(owner.id(), ID);
        assert_eq!(owner.title(), "Sites");
        assert!(owner.is_pending());
        assert!(!format!("{owner:?}").contains(TOKEN));

        for (field, value) in [
            ("version", serde_json::json!(2)),
            ("origin", serde_json::json!("https://example.org/")),
            (
                "origin",
                serde_json::json!("https://example.org@evil.example"),
            ),
            ("origin", serde_json::json!("https://example.org?bad=1")),
            ("origin", serde_json::json!("https://EXAMPLE.ORG")),
            ("origin", serde_json::json!("http://example.org")),
            ("id", serde_json::json!(ID.to_uppercase())),
            ("admin_token", serde_json::json!(&TOKEN[6..])),
            ("admin_token", serde_json::json!(TOKEN.to_uppercase())),
            ("creation_state", serde_json::json!("pending")),
            ("title", serde_json::json!("   ")),
            ("unexpected_field", serde_json::json!(TOKEN)),
        ] {
            let mut invalid = record.clone();
            invalid[field] = value;
            std::fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
            let error = OwnerFile::load(&path).unwrap_err();
            assert_eq!(error, OnlineError::InvalidOwnerFile);
            assert!(!format!("{error} {error:?}").contains(TOKEN));
        }

        let raw = serde_json::to_string(&record).unwrap();
        std::fs::write(&path, raw.replacen('{', "{\"version\":1,", 1)).unwrap();
        assert_eq!(
            OwnerFile::load(&path).unwrap_err(),
            OnlineError::InvalidOwnerFile
        );
        std::fs::write(&path, [bytes, vec![b' '; 8192]].concat()).unwrap();
        assert_eq!(
            OwnerFile::load(&path).unwrap_err(),
            OnlineError::InvalidOwnerFile
        );
    }

    #[test]
    fn writing_a_new_pending_record_preserves_existing_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sites.ridgecast-online");
        let first = OwnerFile::new("example.org", " Sites  ").unwrap();
        let second = OwnerFile::new("https://example.org", "Other sites").unwrap();
        assert_ne!(first.id(), second.id());
        assert_eq!(first.origin(), "https://example.org");
        assert_eq!(first.title(), "Sites");
        std::fs::write(&path, b"unrelated").unwrap();
        assert_eq!(first.write_new(&path), Err(OnlineError::OwnerFileExists));
        assert_eq!(std::fs::read(&path).unwrap(), b"unrelated");
        std::fs::remove_file(&path).unwrap();
        first.write_new(&path).unwrap();
        assert_eq!(second.write_new(&path), Err(OnlineError::OwnerFileExists));
        assert!(first.matches(&OwnerFile::load(&path).unwrap()));
    }

    #[test]
    fn marking_active_changes_only_the_matching_creation_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sites.ridgecast-online");
        let mut wire = pending_record();
        wire["title"] = serde_json::json!("A title mentioning \"creation_state\":\"p\"");
        std::fs::write(&path, serde_json::to_vec_pretty(&wire).unwrap()).unwrap();
        let mut first = OwnerFile::load(&path).unwrap();
        let mut also_pending = first.clone();
        first.mark_active(&path).unwrap();
        assert!(!first.is_pending());
        assert!(first.matches(&OwnerFile::load(&path).unwrap()));
        wire["creation_state"] = serde_json::json!("a");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            serde_json::to_vec_pretty(&wire).unwrap()
        );
        also_pending.mark_active(&path).unwrap();
        assert!(also_pending.matches(&first));

        std::fs::remove_file(&path).unwrap();
        let second = OwnerFile::new("https://example.org", "Other sites").unwrap();
        second.write_new(&path).unwrap();
        assert_eq!(first.mark_active(&path), Err(OnlineError::OwnerFileChanged));
        assert!(second.matches(&OwnerFile::load(&path).unwrap()));
    }

    #[test]
    fn a_confirmed_unpublished_file_cannot_be_reactivated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sites.ridgecast-online");
        let mut file = OwnerFile::new("https://example.org", "Sites").unwrap();
        file.write_new(&path).unwrap();
        let mut stale = file.clone();
        file.mark_unpublished(&path).unwrap();
        assert!(file.is_unpublished());
        assert!(!file.is_pending());
        assert_eq!(stale.mark_active(&path), Err(OnlineError::OwnerFileChanged));
        assert!(file.matches(&OwnerFile::load(&path).unwrap()));
    }
}
