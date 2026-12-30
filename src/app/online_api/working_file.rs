//! Private, local working copies of online networks.

use super::owner_file::{persist_private_file, serialize_token};
use super::{
    Access, BoundedOutput, ClientAuthority, MeshState, OnlineClient, OnlineError, OwnerFile,
    PreparedSave, SaveRequest, ShareLink, Snapshot, deserialize_token, lower_hex, new_request_id,
    origin_text, parse_origin, valid_admin_token, valid_request_id, valid_uuid,
    validate_finite_numbers,
};
use crate::graph::models::NodeId;
use crate::network_file::MAX_NETWORK_FILE_BYTES;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zeroize::Zeroizing;

const WORKING_VERSION: u8 = 2;
const EPOCH_RECOVERY_VERSION: u8 = 3;
// The local draft can include the same settings and optional link evidence as
// a local network file, with space for the baseline and escaped save body.
const MAX_FILE_BYTES: u64 = MAX_NETWORK_FILE_BYTES + 8 * 1024 * 1024;

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Credential {
    Invitation {
        #[serde(
            deserialize_with = "deserialize_token",
            serialize_with = "serialize_token"
        )]
        token: Zeroizing<String>,
    },
    Admin {
        #[serde(
            deserialize_with = "deserialize_token",
            serialize_with = "serialize_token"
        )]
        token: Zeroizing<String>,
        #[serde(skip)]
        unpublished: bool,
    },
    Publisher,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Connection {
    origin: String,
    id: String,
    credential: Credential,
}

#[derive(Clone)]
pub(crate) struct WorkingConnection(Connection);

impl fmt::Debug for WorkingConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkingConnection").finish_non_exhaustive()
    }
}

impl WorkingConnection {
    pub(crate) fn for_link(link: ShareLink) -> Self {
        Self(Connection {
            origin: origin_text(&link.origin).to_owned(),
            id: link.id().to_owned(),
            credential: Credential::Invitation { token: link.token },
        })
    }

    pub(crate) fn for_admin(file: OwnerFile) -> Self {
        Self(Connection {
            origin: file.origin().to_owned(),
            id: file.id().to_owned(),
            credential: Credential::Admin {
                token: Zeroizing::new(file.admin_token().to_owned()),
                unpublished: file.is_unpublished(),
            },
        })
    }

    pub(crate) fn for_publisher(origin: &str, id: &str) -> Result<Self, OnlineError> {
        if !valid_uuid(id) {
            return Err(OnlineError::InvalidInput);
        }
        Ok(Self(Connection {
            origin: OnlineClient::publisher_origin(origin)?,
            id: id.to_owned(),
            credential: Credential::Publisher,
        }))
    }

    pub(crate) fn origin(&self) -> &str {
        &self.0.origin
    }

    pub(crate) fn id(&self) -> &str {
        &self.0.id
    }

    pub(crate) fn same_scope(&self, other: &Self) -> bool {
        if self.origin() != other.origin() || self.id() != other.id() {
            return false;
        }
        match (&self.0.credential, &other.0.credential) {
            (Credential::Invitation { token }, Credential::Invitation { token: other }) => {
                token.as_str() == other.as_str()
            }
            (
                Credential::Admin { token, unpublished },
                Credential::Admin {
                    token: other,
                    unpublished: other_unpublished,
                },
            ) => unpublished == other_unpublished && token.as_str() == other.as_str(),
            (Credential::Publisher, Credential::Publisher) => true,
            _ => false,
        }
    }

    pub(crate) fn client(
        &self,
        remembered_publisher: Option<&OnlineClient>,
    ) -> Result<Option<OnlineClient>, OnlineError> {
        match &self.0.credential {
            Credential::Invitation { token } => {
                let link = ShareLink::from_parts(self.origin(), self.id(), token)?;
                OnlineClient::for_link(&link).map(Some)
            }
            Credential::Admin { token, unpublished } => {
                if *unpublished {
                    return Err(OnlineError::NetworkUnpublished);
                }
                OnlineClient::new(
                    parse_origin(self.origin())?,
                    token,
                    ClientAuthority::Admin(self.id().to_owned()),
                )
                .map(Some)
            }
            Credential::Publisher => Ok(remembered_publisher
                .filter(|client| {
                    client.origin() == self.origin() && client.require_publisher().is_ok()
                })
                .cloned()),
        }
    }

    fn validate(&self, snapshot: &Snapshot) -> Result<(), OnlineError> {
        let origin = parse_origin(self.origin()).map_err(|_| OnlineError::InvalidOwnerFile)?;
        let credential_valid = match &self.0.credential {
            Credential::Invitation { token } => snapshot.access.is_guest() && lower_hex(token, 64),
            Credential::Admin { token, unpublished } => {
                snapshot.access == Access::Admin && !unpublished && valid_admin_token(token)
            }
            Credential::Publisher => snapshot.access == Access::Publisher,
        };
        if origin_text(&origin) != self.origin() || !credential_valid {
            return Err(OnlineError::InvalidOwnerFile);
        }
        snapshot
            .validate(Some(self.id()))
            .and_then(|()| {
                snapshot
                    .data
                    .nodes
                    .iter()
                    .try_for_each(|node| super::check_node_bytes(&super::NodeWire(node)))
            })
            .map_err(|_| OnlineError::InvalidOwnerFile)
    }

    fn matches_owner(&self, owner: &OwnerFile) -> bool {
        self.origin() == owner.origin()
            && self.id() == owner.id()
            && matches!(
                &self.0.credential,
                Credential::Admin { token, unpublished: false } if token.as_str() == owner.admin_token()
            )
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record<'a> {
    version: u8,
    revision: String,
    connection: Connection,
    snapshot: Arc<Snapshot>,
    local: Arc<MeshState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prepared: Option<Cow<'a, str>>,
    #[serde(default)]
    sync_blocked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prepared_scope: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery: Option<Arc<RecoveryContext>>,
    #[serde(
        default,
        skip_serializing_if = "BTreeSet::is_empty",
        deserialize_with = "epoch_drafts"
    )]
    epoch_drafts: Arc<BTreeSet<NodeId>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_loaded_at: Option<u64>,
}

fn epoch_drafts<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Arc<BTreeSet<NodeId>>, D::Error> {
    struct DraftIds;
    impl<'de> serde::de::Visitor<'de> for DraftIds {
        type Value = Arc<BTreeSet<NodeId>>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a bounded set of draft site IDs")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut ids = BTreeSet::new();
            while let Some(id) = seq.next_element()? {
                if ids.len() >= super::MAX_NODES || !ids.insert(id) {
                    return Err(serde::de::Error::custom("Too many or duplicate draft IDs"));
                }
            }
            if ids.is_empty() {
                return Err(serde::de::Error::custom("Empty draft identities"));
            }
            Ok(Arc::new(ids))
        }
    }
    input.deserialize_seq(DraftIds)
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecoveryContext {
    /// Previously confirmed profiles for choices that remain unresolved after a partial save.
    pub(crate) required_sites:
        BTreeMap<crate::graph::models::NodeId, Option<crate::graph::models::NodeProfile>>,
    pub(crate) prior_settings: Option<Arc<super::SharedData>>,
    pub(crate) unknown_outcome: bool,
}

#[derive(Clone)]
pub(crate) struct WorkingFile {
    pub(crate) connection: WorkingConnection,
    pub(crate) snapshot: Arc<Snapshot>,
    pub(crate) local: Arc<MeshState>,
    pub(crate) prepared: Option<Arc<PreparedSave>>,
    pub(crate) sync_blocked: bool,
    pub(crate) prepared_scope: Option<[u8; 32]>,
    pub(crate) recovery: Option<Arc<RecoveryContext>>,
    /// These IDs may name other sites after a restore. Keep the distinction
    /// across deferred choices and unconfirmed writes until the host accepts.
    pub(crate) epoch_drafts: Arc<BTreeSet<NodeId>>,
    pub(crate) last_loaded_at: Option<u64>,
    saved_fingerprint: Option<[u8; 32]>,
}

impl fmt::Debug for WorkingFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkingFile").finish_non_exhaustive()
    }
}

impl WorkingFile {
    pub(crate) fn new(
        connection: WorkingConnection,
        snapshot: Arc<Snapshot>,
        local: Arc<MeshState>,
    ) -> Self {
        Self {
            connection,
            snapshot,
            local,
            prepared: None,
            sync_blocked: false,
            prepared_scope: None,
            recovery: None,
            epoch_drafts: Default::default(),
            last_loaded_at: None,
            saved_fingerprint: None,
        }
    }

    /// Version 3 requires identity evidence that a v2 reader cannot interpret.
    /// Only unresolved drafts or updates awaiting a receipt can own a marker.
    fn record_version(&self) -> Result<u8, OnlineError> {
        use super::NodeChange;
        if self.epoch_drafts.is_empty() {
            return Ok(WORKING_VERSION);
        }
        let pending: HashSet<_> = self
            .prepared
            .iter()
            .flat_map(|save| &save.request.changes)
            .filter_map(|change| match change {
                NodeChange::Create { node } | NodeChange::Update { node, .. } => Some(node.id),
                NodeChange::Delete { .. } => None,
            })
            .collect();
        if self.epoch_drafts.len() > super::MAX_NODES
            || self.epoch_drafts.iter().any(|id| {
                !pending.contains(id)
                    && !self.recovery.as_ref().is_some_and(|review| {
                        review.required_sites.get(id).is_some_and(Option::is_some)
                    })
            })
        {
            return Err(OnlineError::InvalidOwnerFile);
        }
        Ok(EPOCH_RECOVERY_VERSION)
    }

    pub(crate) fn load(path: &Path) -> Result<Self, OnlineError> {
        if !OwnerFile::recognizes_path(path) {
            return Err(OnlineError::InvalidOwnerFile);
        }
        let mut file = open_regular_file(path, false)?;
        file.try_lock_shared()
            .map_err(|_| OnlineError::OwnerFileUnavailable)?;
        let bytes = read_bytes(&mut file)?;
        drop(file);
        let record: Record<'_> =
            serde_json::from_slice(&bytes).map_err(|_| OnlineError::InvalidOwnerFile)?;
        if !matches!(record.version, WORKING_VERSION | EPOCH_RECOVERY_VERSION)
            || !valid_request_id(&record.revision)
        {
            return Err(OnlineError::InvalidOwnerFile);
        }
        let connection = WorkingConnection(record.connection);
        connection.validate(&record.snapshot)?;
        validate_local(&record.local)?;
        let prepared = record
            .prepared
            .map(|body| {
                let body = body.into_owned().into_bytes();
                let request = validate_save_body(&body, &record.snapshot)?;
                Ok(Arc::new(PreparedSave { request, body }))
            })
            .transpose()?;
        let file = Self {
            connection,
            snapshot: record.snapshot,
            local: record.local,
            prepared,
            sync_blocked: record.sync_blocked,
            prepared_scope: record.prepared_scope,
            recovery: record.recovery,
            epoch_drafts: record.epoch_drafts,
            last_loaded_at: record.last_loaded_at,
            saved_fingerprint: Some(Sha256::digest(&bytes[..]).into()),
        };
        if file.record_version()? != record.version {
            return Err(OnlineError::InvalidOwnerFile);
        }
        Ok(file)
    }

    pub(crate) fn write_new(&mut self, path: &Path) -> Result<(), OnlineError> {
        self.write(path, |_| Ok(None))
    }

    pub(crate) fn replace(&mut self, path: &Path) -> Result<(), OnlineError> {
        let expected = self
            .saved_fingerprint
            .ok_or(OnlineError::OwnerFileChanged)?;
        self.write(path, |destination| {
            let mut file = lock_current(destination)?;
            if file_fingerprint(&mut file)? != expected {
                return Err(OnlineError::OwnerFileChanged);
            }
            Ok(Some(file))
        })
    }

    pub(crate) fn upgrade(&mut self, path: &Path, owner: &OwnerFile) -> Result<(), OnlineError> {
        if owner.is_unpublished() || !self.connection.matches_owner(owner) {
            return Err(OnlineError::OwnerFileChanged);
        }
        self.write(path, |destination| {
            let mut file = lock_current(destination)?;
            let (saved, _) =
                OwnerFile::read(&mut file).map_err(|_| OnlineError::OwnerFileChanged)?;
            if !saved.matches(owner) {
                return Err(OnlineError::OwnerFileChanged);
            }
            Ok(Some(file))
        })
    }

    fn write(
        &mut self,
        path: &Path,
        check_target: impl FnOnce(&Path) -> Result<Option<File>, OnlineError>,
    ) -> Result<(), OnlineError> {
        let (parent, destination) = destination(path)?;
        self.connection.validate(&self.snapshot)?;
        validate_local(&self.local)?;
        let prepared = self.prepared.as_deref().map(|save| {
            if validate_save_body(&save.body, &self.snapshot)? != save.request {
                return Err(OnlineError::InvalidOwnerFile);
            }
            let body =
                std::str::from_utf8(&save.body).map_err(|_| OnlineError::InvalidOwnerFile)?;
            Ok(Cow::Borrowed(body))
        });
        let record = Record {
            version: self.record_version()?,
            revision: new_request_id().map_err(|_| OnlineError::OwnerFileUnavailable)?,
            connection: self.connection.0.clone(),
            snapshot: Arc::clone(&self.snapshot),
            local: Arc::clone(&self.local),
            prepared: prepared.transpose()?,
            sync_blocked: self.sync_blocked,
            prepared_scope: self.prepared_scope,
            recovery: self.recovery.clone(),
            epoch_drafts: self.epoch_drafts.clone(),
            last_loaded_at: self.last_loaded_at,
        };
        let mut output = BoundedOutput::new(MAX_FILE_BYTES);
        let result = serde_json::to_writer(&mut output, &record);
        let bytes = Zeroizing::new(output.bytes);
        result.map_err(|_| {
            if output.exceeded {
                OnlineError::TooLarge
            } else {
                OnlineError::InvalidOwnerFile
            }
        })?;
        let mut temporary = tempfile::NamedTempFile::new_in(&parent)
            .map_err(|_| OnlineError::OwnerFileUnavailable)?;
        temporary
            .write_all(&bytes)
            .and_then(|()| temporary.as_file().sync_all())
            .map_err(|_| OnlineError::OwnerFileUnavailable)?;
        let locked = check_target(&destination)?;
        persist_private_file(
            temporary.into_temp_path(),
            &destination,
            &parent,
            locked.is_some(),
        )
        .map_err(|error| {
            if error.kind() == ErrorKind::AlreadyExists {
                OnlineError::OwnerFileExists
            } else {
                OnlineError::OwnerFileUnavailable
            }
        })?;
        self.saved_fingerprint = Some(Sha256::digest(&bytes[..]).into());
        Ok(())
    }
}

fn validate_local(state: &MeshState) -> Result<(), OnlineError> {
    validate_finite_numbers(state).map_err(|_| OnlineError::InvalidOwnerFile)?;
    let mut ids = HashSet::with_capacity(state.nodes.len());
    if state.nodes.iter().any(|node| !ids.insert(node.id)) {
        return Err(OnlineError::InvalidOwnerFile);
    }
    Ok(())
}

fn validate_save_body(body: &[u8], snapshot: &Snapshot) -> Result<SaveRequest, OnlineError> {
    if body.len() as u64 > super::MAX_REQUEST_BYTES {
        return Err(OnlineError::InvalidOwnerFile);
    }
    let request = serde_json::from_slice(body).map_err(|_| OnlineError::InvalidOwnerFile)?;
    // Require the same wire content produced by the normal encoder. Property
    // order and whitespace may differ, and the receipt covers the original bytes.
    let supplied: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| OnlineError::InvalidOwnerFile)?;
    let encoded = serde_json::to_value(&request).map_err(|_| OnlineError::InvalidOwnerFile)?;
    if supplied != encoded {
        return Err(OnlineError::InvalidOwnerFile);
    }
    validate_request(&request, snapshot)?;
    Ok(request)
}

fn validate_request(request: &SaveRequest, snapshot: &Snapshot) -> Result<(), OnlineError> {
    use super::NodeChange;

    if request.is_empty()
        || request.epoch != snapshot.epoch
        || !valid_request_id(&request.request_id)
        || request.changes.len() > super::MAX_CHANGES
    {
        return Err(OnlineError::InvalidOwnerFile);
    }
    // Reconstruct the changes relative to the saved baseline. Reusing diff
    // verifies permissions, changed fields, references, node IDs and revisions.
    let mut data = snapshot.data.clone();
    let mut nodes: BTreeMap<_, _> = data.nodes.drain(..).map(|node| (node.id, node)).collect();
    for change in &request.changes {
        match change {
            NodeChange::Create { node } | NodeChange::Update { node, .. } => {
                nodes.insert(node.id, node.as_ref().clone());
            }
            NodeChange::Delete { id, .. } => {
                nodes.remove(id);
            }
        }
    }
    data.nodes = nodes.into_values().collect();
    if let Some(metadata) = &request.metadata {
        data.frequency_mhz = metadata.frequency_mhz;
        data.systems.clone_from(&metadata.systems);
        data.groups.clone_from(&metadata.groups);
    }
    let expected = snapshot
        .diff(&data, request.request_id.clone())
        .map_err(|_| OnlineError::InvalidOwnerFile)?;
    if expected != *request {
        return Err(OnlineError::InvalidOwnerFile);
    }
    Ok(())
}

fn destination(path: &Path) -> Result<(PathBuf, PathBuf), OnlineError> {
    if !OwnerFile::recognizes_path(path) {
        return Err(OnlineError::InvalidOwnerFile);
    }
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()
        .map_err(|_| OnlineError::OwnerFileUnavailable)?;
    let name = path.file_name().ok_or(OnlineError::InvalidOwnerFile)?;
    let destination = parent.join(name);
    Ok((parent, destination))
}

fn open_regular_file(path: &Path, write: bool) -> Result<File, OnlineError> {
    if !path
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_file())
    {
        return Err(OnlineError::OwnerFileUnavailable);
    }
    OpenOptions::new()
        .read(true)
        .write(write)
        .open(path)
        .map_err(|_| OnlineError::OwnerFileUnavailable)
}

fn read_bytes(file: &mut File) -> Result<Zeroizing<Vec<u8>>, OnlineError> {
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| OnlineError::OwnerFileUnavailable)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(OnlineError::InvalidOwnerFile);
    }
    Ok(bytes)
}

fn file_fingerprint(file: &mut File) -> Result<[u8; 32], OnlineError> {
    let mut file = file.take(MAX_FILE_BYTES + 1);
    let mut digest = Sha256::new();
    let mut buffer = Zeroizing::new([0u8; 16 * 1024]);
    loop {
        let count = file
            .read(buffer.as_mut())
            .map_err(|_| OnlineError::OwnerFileUnavailable)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    if file.limit() == 0 {
        return Err(OnlineError::OwnerFileChanged);
    }
    Ok(digest.finalize().into())
}

fn lock_current(path: &Path) -> Result<File, OnlineError> {
    let file = open_regular_file(path, true)?;
    file.try_lock()
        .map_err(|_| OnlineError::OwnerFileUnavailable)?;
    // A writer may have already replaced the path after this handle opened.
    // Its lock protects the current path only if the handles still match.
    let current = open_regular_file(path, false)?;
    if !same_file(&file, &current).map_err(|_| OnlineError::OwnerFileUnavailable)? {
        return Err(OnlineError::OwnerFileChanged);
    }
    Ok(file)
}

#[cfg(unix)]
fn same_file(first: &File, second: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let first = first.metadata()?;
    let second = second.metadata()?;
    Ok(first.dev() == second.dev() && first.ino() == second.ino())
}

#[cfg(windows)]
fn same_file(first: &File, second: &File) -> io::Result<bool> {
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    fn identity(file: &File) -> io::Result<(u32, u32, u32)> {
        let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
        // SAFETY: the handle is live and the output is read only after success.
        let info = unsafe {
            if GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) == 0 {
                return Err(io::Error::last_os_error());
            }
            info.assume_init()
        };
        Ok((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    }

    Ok(identity(first)? == identity(second)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::online_api::{Access, RowRevision, SharedData, new_request_id};
    use crate::graph::models::NodeProfile;

    const ORIGIN: &str = "https://example.org";
    const ID: &str = "b26a49db-2f78-46f1-af92-822b530a421a";
    const TOKEN: &str = "bd08d6c3d6d9c75c3e0015d59a97b0cc10c071ef25dafbb3d07aee3285c2c10a";

    fn snapshot(id: &str, access: Access) -> Arc<Snapshot> {
        let mut state = crate::graph::routing::MeshNetwork::new().to_state();
        state.nodes.push(NodeProfile {
            id: 1,
            name: "Hilltop".into(),
            ..Default::default()
        });
        Arc::new(Snapshot {
            id: id.into(),
            title: "Sites".into(),
            access,
            epoch: "0123456789abcdef0123456789abcdef".into(),
            metadata_revision: 1,
            next_node_id: 2,
            data: SharedData::capture(&state).unwrap(),
            revisions: vec![RowRevision { id: 1, revision: 1 }],
        })
    }

    fn working(connection: WorkingConnection, access: Access) -> WorkingFile {
        let snapshot = snapshot(connection.id(), access);
        let local = Arc::new(snapshot.data.clone().into_mesh_state(snapshot.next_node_id));
        WorkingFile::new(connection, snapshot, local)
    }

    #[test]
    fn working_file_recovers_local_edits_and_exact_in_flight_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sites.ridgecast-online");
        let link = ShareLink::from_parts(ORIGIN, ID, TOKEN).unwrap();
        let mut file = working(WorkingConnection::for_link(link), Access::Edit);
        Arc::make_mut(&mut file.local).nodes[0].name = "Sent edit".into();
        let mut prepared = file
            .snapshot
            .diff(
                &SharedData::capture(&file.local).unwrap(),
                new_request_id().unwrap(),
            )
            .unwrap()
            .prepare()
            .unwrap();
        prepared.body.splice(..0, *b" \n");
        let exact_body = prepared.body.clone();
        file.prepared = Some(Arc::new(prepared));
        let draft = Arc::make_mut(&mut file.local);
        draft.nodes[0].name = "Later edit".into();
        draft.coverage_range_m = Some(1200.0);
        file.sync_blocked = true;
        file.write_new(&path).unwrap();

        let loaded = WorkingFile::load(&path).unwrap();
        assert_eq!(loaded.connection.origin(), ORIGIN);
        assert_eq!(loaded.connection.id(), ID);
        assert_eq!(loaded.snapshot.data.nodes[0].name, "Hilltop");
        assert_eq!(loaded.local.nodes[0].name, "Later edit");
        assert_eq!(loaded.local.coverage_range_m, Some(1200.0));
        assert_eq!(loaded.prepared.as_ref().unwrap().body, exact_body);
        assert!(loaded.sync_blocked);
        assert!(!format!("{loaded:?} {:?}", loaded.connection).contains(TOKEN));
    }

    #[test]
    fn a_recovered_save_must_match_its_baseline_and_credential_scope() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sites.ridgecast-online");
        let link = ShareLink::from_parts(ORIGIN, ID, TOKEN).unwrap();
        let mut file = working(WorkingConnection::for_link(link), Access::Edit);
        Arc::make_mut(&mut file.local).nodes[0].name = "Sent edit".into();
        file.prepared = Some(Arc::new(
            file.snapshot
                .diff(
                    &SharedData::capture(&file.local).unwrap(),
                    new_request_id().unwrap(),
                )
                .unwrap()
                .prepare()
                .unwrap(),
        ));
        file.write_new(&path).unwrap();
        let original = std::fs::read(&path).unwrap();
        let mut record: serde_json::Value = serde_json::from_slice(&original).unwrap();
        record["snapshot"]["revisions"][0]["revision"] = 2.into();
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert_eq!(
            WorkingFile::load(&path).unwrap_err(),
            OnlineError::InvalidOwnerFile
        );
        let mut record: serde_json::Value = serde_json::from_slice(&original).unwrap();
        record["snapshot"]["access"] = "admin".into();
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert_eq!(
            WorkingFile::load(&path).unwrap_err(),
            OnlineError::InvalidOwnerFile
        );
    }

    #[test]
    fn publisher_files_require_a_matching_remembered_publisher() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sites.ridgecast-online");
        let connection = WorkingConnection::for_publisher(ORIGIN, ID).unwrap();
        let guest = WorkingConnection::for_link(ShareLink::from_parts(ORIGIN, ID, TOKEN).unwrap());
        assert!(!connection.same_scope(&guest));
        let other_link = ShareLink::from_parts(ORIGIN, ID, &"1".repeat(64)).unwrap();
        assert!(!guest.same_scope(&WorkingConnection::for_link(other_link)));

        working(connection.clone(), Access::Publisher)
            .write_new(&path)
            .unwrap();
        let file = WorkingFile::load(&path).unwrap();
        assert!(file.connection.same_scope(&connection));
        assert!(!std::fs::read_to_string(&path).unwrap().contains(TOKEN));
        let exact_host = OnlineClient::for_publisher(ORIGIN, TOKEN).unwrap();
        let wrong_port = OnlineClient::for_publisher("https://example.org:8443", TOKEN).unwrap();
        let guest = guest.client(None).unwrap().unwrap();
        assert!(file.connection.client(Some(&exact_host)).unwrap().is_some());
        for client in [None, Some(&guest), Some(&wrong_port)] {
            assert!(file.connection.client(client).unwrap().is_none());
        }
    }

    #[test]
    fn legacy_upgrade_checks_the_current_file_and_connected_network() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sites.ridgecast-online");
        let mut owner = OwnerFile::new(ORIGIN, "Sites").unwrap();
        owner.write_new(&path).unwrap();
        owner.mark_active(&path).unwrap();
        let mut wrong = working(
            WorkingConnection::for_admin(OwnerFile::new(ORIGIN, "Other sites").unwrap()),
            Access::Admin,
        );
        assert!(wrong.upgrade(&path, &owner).is_err());
        assert!(OwnerFile::load(&path).unwrap().matches(&owner));

        let mut file = working(WorkingConnection::for_admin(owner.clone()), Access::Admin);
        assert_eq!(file.write_new(&path), Err(OnlineError::OwnerFileExists));
        file.upgrade(&path, &owner).unwrap();
        assert!(wrong.upgrade(&path, &owner).is_err());
        assert_eq!(
            WorkingFile::load(&path).unwrap().connection.id(),
            owner.id()
        );
        assert!(OwnerFile::load(&path).is_err());
    }

    #[test]
    fn stale_writers_cannot_replace_a_newer_revision() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sites.ridgecast-online");
        let mut first = working(
            WorkingConnection::for_publisher(ORIGIN, ID).unwrap(),
            Access::Publisher,
        );
        first.write_new(&path).unwrap();
        let mut stale = WorkingFile::load(&path).unwrap();
        Arc::make_mut(&mut first.local).nodes[0].name = "New draft".into();
        first.replace(&path).unwrap();
        assert_eq!(stale.replace(&path), Err(OnlineError::OwnerFileChanged));
        assert_eq!(
            WorkingFile::load(&path).unwrap().local.nodes[0].name,
            "New draft"
        );
    }
}
