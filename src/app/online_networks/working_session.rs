use super::{
    Access, MeshNetwork, MeshState, OnlineClient, OnlineError, Opened, PathBuf, SharedData,
    Snapshot, WorkingConnection, WorkingFile, loaded_document_baseline, new_request_id, publisher,
};
use crate::app::online_api::RecoveryContext;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SyncState {
    InSync,
    Checking,
    Offline,
    CredentialsRequired,
    Conflict,
    AccessEnded,
    LocalError,
    Invalid,
}

impl SyncState {
    pub(super) fn retryable(self) -> bool {
        matches!(self, Self::Checking | Self::Offline)
    }
}

pub(super) struct SavedWork {
    pub(super) file: WorkingFile,
    pub(super) revision: u64,
    pub(super) sync: SyncState,
    pub(super) pending: bool,
    pub(super) attempted_online: bool,
    pub(super) message: Option<String>,
    pub(super) host_snapshot: Option<Box<Snapshot>>,
}

#[derive(Clone, Copy)]
pub(super) enum Transfer {
    Local(SyncState),
    Online { check_connection: bool },
}

pub(super) fn has_pending(file: &WorkingFile) -> bool {
    file.prepared.is_some()
        || SharedData::capture(&file.local).map_or(true, |data| data != file.snapshot.data)
}

pub(super) fn default_path(
    connection: &WorkingConnection,
    invitation: Option<&str>,
) -> Result<PathBuf, OnlineError> {
    let identity = zeroize::Zeroizing::new(format!(
        "{}\n{}\n{}",
        connection.origin(),
        connection.id(),
        invitation.unwrap_or("publisher"),
    ));
    let digest = ring::digest::digest(&ring::digest::SHA256, identity.as_bytes());
    let name: String = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    directories::ProjectDirs::from("com", "ridgecast", "ridgecast")
        .map(|dirs| dirs.data_local_dir().join("online-networks"))
        .map(|dir| dir.join(format!("{name}.ridgecast-online")))
        .ok_or(OnlineError::OwnerFileUnavailable)
}

pub(super) fn is_managed_publisher_file(file: &WorkingFile, path: &Path) -> bool {
    file.snapshot.access == Access::Publisher
        && default_path(&file.connection, None).is_ok_and(|expected| path == expected)
}

pub(super) fn reopen_file(
    file: WorkingFile,
    path: PathBuf,
    session: Option<&OnlineClient>,
) -> Result<Opened, OnlineError> {
    let mut notice = None;
    let client = if file.snapshot.access != Access::Publisher {
        file.connection.client(None)?
    } else if is_managed_publisher_file(&file, &path) {
        match file.connection.client(session)? {
            Some(client) => Some(client),
            None => publisher::saved_client(file.connection.origin()).unwrap_or_else(|error| {
                notice = Some(error.to_string());
                None
            }),
        }
    } else {
        // A copied file can contain pending writes. Only use publisher credentials for
        // RidgeCast's own working file, at its expected path for this host and network.
        notice = Some("This publisher file is a local copy. Use Manage Published Networks to open the connected working file.".into());
        None
    };
    let mut opened = open_file(file, path, client, false, false);
    opened.credential_notice = notice;
    Ok(opened)
}

pub(super) fn open_file(
    file: WorkingFile,
    path: PathBuf,
    client: Option<OnlineClient>,
    connected: bool,
    refresh: bool,
) -> Opened {
    let pending = has_pending(&file);
    let mesh = MeshNetwork::from_state((*file.local).clone());
    let baseline = loaded_document_baseline(&mesh);
    Opened {
        client,
        file,
        path,
        mesh,
        baseline,
        connected,
        checked_at: connected.then(unix_seconds).flatten(),
        pending,
        refresh,
        credential_notice: None,
    }
}

pub(super) fn new_file(
    connection: WorkingConnection,
    snapshot: Snapshot,
    state: MeshState,
) -> WorkingFile {
    let mut file = WorkingFile::new(connection, Arc::new(snapshot), Arc::new(state));
    file.last_loaded_at = unix_seconds();
    file
}

pub(super) fn unix_seconds() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|age| age.as_secs())
}

pub(super) fn save_work(
    mut file: WorkingFile,
    path: &Path,
    local: Arc<MeshState>,
    revision: u64,
    client: Option<&OnlineClient>,
    transfer: Transfer,
    network_allowed: impl FnOnce() -> bool,
) -> Result<SavedWork, OnlineError> {
    file.local = local;
    let data = SharedData::capture(&file.local);
    let mut pending = file.prepared.is_some()
        || data
            .as_ref()
            .map_or(true, |data| *data != file.snapshot.data);
    let online = matches!(transfer, Transfer::Online { .. });
    let mut preparation_error_for_credential_change = false;
    if online
        && !file.sync_blocked
        && file.prepared.is_some()
        && let Some(client) = client
        && file
            .prepared_scope
            .map_or(file.snapshot.access == Access::Publisher, |scope| {
                scope != client.receipt_scope()
            })
    {
        pause_upload(&mut file, true);
        preparation_error_for_credential_change = true;
    }
    let can_upload =
        online && !file.sync_blocked && super::can_edit_nodes(Some(file.snapshot.access), false);
    let create_request = can_upload && client.is_some() && pending && file.prepared.is_none();
    let mut preparation_error = None;
    if create_request {
        let request = data.and_then(|data| file.snapshot.diff(&data, new_request_id()?));
        match request {
            Ok(request) if request.is_empty() => pending = false,
            Ok(request) => match request.prepare() {
                Ok(request) => {
                    file.prepared = Some(Arc::new(request));
                    file.prepared_scope = client.map(OnlineClient::receipt_scope);
                }
                Err(error) => preparation_error = Some(error),
            },
            Err(error) => preparation_error = Some(error),
        }
    }

    // Once a request leaves this process its identity must survive a crash or restart.
    file.replace(path)?;
    let mut result = SavedWork {
        file,
        revision,
        sync: SyncState::InSync,
        pending,
        attempted_online: online,
        message: None,
        host_snapshot: None,
    };
    if result.file.sync_blocked {
        result.sync = SyncState::Conflict;
        if preparation_error_for_credential_change {
            result.message = Some("The current credential cannot recover this upload’s receipt. Review the saved draft against the host’s current version.".into());
        }
    } else if let Transfer::Local(state) = transfer {
        result.sync = state;
    } else if !network_allowed() {
        result.sync = SyncState::Offline;
        result.attempted_online = false;
    } else if let Some(error) = preparation_error {
        result.sync = SyncState::Invalid;
        result.message = Some(error.to_string());
    } else if let Some(client) = client {
        if let Some(request) = result.file.prepared.clone() {
            let snapshot = result.file.snapshot.clone();
            match client.save(&snapshot.id, &request).and_then(|reply| {
                let mut updated = (*snapshot).clone();
                updated.apply_save(request.request(), reply)?;
                Ok(updated)
            }) {
                Ok(updated) => {
                    let mut confirmed = result.file.clone();
                    let local = Arc::make_mut(&mut confirmed.local);
                    local.next_node_id = local.next_node_id.max(updated.next_node_id);
                    confirmed.snapshot = Arc::new(updated);
                    confirmed.prepared = None;
                    confirmed.prepared_scope = None;
                    confirmed.sync_blocked = confirmed.recovery.is_some();
                    if let Err(error) = confirmed.replace(path) {
                        result.sync = SyncState::LocalError;
                        result.message = Some(format!(
                            "RidgeCast could not record the host's reply in the working file. {error}"
                        ));
                    } else {
                        result.pending = has_pending(&confirmed);
                        if confirmed.sync_blocked {
                            result.sync = SyncState::Conflict;
                            result.message = Some(
                                "Approved changes uploaded. Remaining edits are saved for review."
                                    .into(),
                            );
                        }
                        result.file = confirmed;
                    }
                }
                Err(error) => {
                    let diagnostic = if matches!(
                        error,
                        OnlineError::NodeConflict | OnlineError::NodeIdConflict
                    ) {
                        client.open(&snapshot.id).map_or_else(
                            |_| None,
                            |latest| {
                                let details = request.request().describe_conflict(
                                    error.clone(),
                                    &snapshot,
                                    &latest,
                                );
                                result.host_snapshot = Some(Box::new(latest));
                                Some(details)
                            },
                        )
                    } else {
                        None
                    };
                    sync_error(&mut result, path, error, diagnostic);
                }
            }
        } else if matches!(
            transfer,
            Transfer::Online {
                check_connection: true
            }
        ) {
            match client.open(&result.file.snapshot.id) {
                Ok(snapshot) => result.host_snapshot = Some(Box::new(snapshot)),
                Err(error) => {
                    result.sync = if error.is_access_denied() {
                        SyncState::AccessEnded
                    } else {
                        SyncState::Offline
                    };
                    result.message = Some(error.to_string());
                }
            }
        }
    } else {
        result.sync = SyncState::CredentialsRequired;
    }
    Ok(result)
}

fn pause_upload(file: &mut WorkingFile, unknown_outcome: bool) {
    file.sync_blocked = true;
    let context = file.recovery.get_or_insert_with(|| {
        Arc::new(RecoveryContext {
            required_sites: Default::default(),
            prior_settings: None,
            unknown_outcome: false,
        })
    });
    Arc::make_mut(context).unknown_outcome |= unknown_outcome;
}

fn sync_error(
    result: &mut SavedWork,
    path: &Path,
    error: OnlineError,
    diagnostic: Option<OnlineError>,
) {
    result.sync = if error.is_access_denied() {
        SyncState::AccessEnded
    } else if (error.is_ambiguous() && error != OnlineError::ExpiredRequest)
        || matches!(
            error,
            OnlineError::Offline | OnlineError::RateLimited | OnlineError::Maintenance
        )
    {
        SyncState::Offline
    } else {
        // Keep the captured request for inspection. Only a recognized atomic rejection
        // allows the recovery preview to offer unrelated edits without individual approval.
        let confirmed_rejection = matches!(
            error,
            OnlineError::NodeConflict
                | OnlineError::NodeIdConflict
                | OnlineError::MetadataConflict
                | OnlineError::InvalidReference
        );
        let mut paused = result.file.clone();
        pause_upload(&mut paused, !confirmed_rejection);
        if let Err(error) = paused.replace(path) {
            result.message = Some(format!("Could not record the upload decision. {error}"));
            result.sync = SyncState::LocalError;
            return;
        }
        result.file = paused;
        SyncState::Conflict
    };
    result.message = Some(format!(
        "{} Your changes are saved in the working file.",
        diagnostic.unwrap_or(error),
    ));
}

#[cfg(test)]
mod tests {
    use super::super::conflict::{Choice, Preview, Selection};
    use super::*;
    use crate::app::online_api::{Access, NodeChange, RowRevision, ShareLink};
    use crate::graph::models::NodeProfile;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    fn working_file() -> WorkingFile {
        let id = "10000000-0000-4000-8000-000000000001";
        let link = ShareLink::from_parts("https://mesh.example.org", id, &"ab".repeat(32)).unwrap();
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            name: "Hilltop".into(),
            ..Default::default()
        });
        let state = mesh.to_state();
        let snapshot = Snapshot {
            id: id.into(),
            title: "Test network".into(),
            access: Access::Edit,
            epoch: "ab".repeat(32),
            metadata_revision: 1,
            next_node_id: 2,
            data: SharedData::capture(&state).unwrap(),
            revisions: vec![RowRevision { id: 1, revision: 1 }],
        };
        new_file(WorkingConnection::for_link(link), snapshot, state)
    }

    #[test]
    fn only_the_managed_working_file_can_reuse_publisher_access() {
        let mut file = working_file();
        Arc::make_mut(&mut file.snapshot).access = Access::Publisher;
        let host = file.connection.origin();
        let session = OnlineClient::for_publisher(host, &"cd".repeat(32)).unwrap();
        file.connection = WorkingConnection::for_publisher(host, &file.snapshot.id).unwrap();
        let managed = default_path(&file.connection, None).unwrap();
        let copy = managed.with_file_name("shared-copy.ridgecast-online");

        let local_copy = reopen_file(file.clone(), copy, Some(&session)).unwrap();
        assert!(local_copy.client.is_none());
        assert!(local_copy.credential_notice.is_some());

        let reopened = reopen_file(file, managed, Some(&session)).unwrap();
        assert_eq!(reopened.client.unwrap().origin(), session.origin());
        assert!(reopened.credential_notice.is_none());
    }

    #[test]
    fn offline_work_survives_reopening_before_sync() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("field-trip.ridgecast-online");
        let mut file = working_file();
        file.write_new(&path).unwrap();
        let mut edited = (*file.local).clone();
        edited.nodes[0].name = "Moved site".into();
        let outcome = save_work(
            file,
            &path,
            Arc::new(edited),
            4,
            None,
            Transfer::Local(SyncState::Offline),
            || panic!("Work Offline must not attempt a connection"),
        )
        .unwrap();
        assert!(outcome.pending);
        let reopened = WorkingFile::load(&path).unwrap();
        assert_eq!(reopened.local.nodes[0].name, "Moved site");
        assert_eq!(reopened.snapshot.data.nodes[0].name, "Hilltop");
        assert!(reopened.prepared.is_none());
        assert!(has_pending(&reopened));
    }

    #[test]
    fn coverage_changes_never_prepare_a_shared_save() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("coverage.ridgecast-online");
        let mut file = working_file();
        file.write_new(&path).unwrap();
        let mut edited = (*file.local).clone();
        edited.nodes[0].coverage_range_m = Some(3000.0);
        let result = save_work(
            file,
            &path,
            Arc::new(edited),
            5,
            None,
            Transfer::Local(SyncState::Offline),
            || unreachable!(),
        )
        .unwrap();
        assert!(!result.pending);
        assert_eq!(
            WorkingFile::load(&path).unwrap().local.nodes[0].coverage_range_m,
            Some(3000.0)
        );
    }

    #[test]
    fn switching_offline_during_checkpoint_preserves_the_request_without_sending() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("checkpoint.ridgecast-online");
        let mut file = working_file();
        file.write_new(&path).unwrap();
        let client = file.connection.client(None).unwrap().unwrap();
        let mut edited = (*file.local).clone();
        edited.nodes[0].name = "Pending edit".into();
        let result = save_work(
            file,
            &path,
            Arc::new(edited),
            6,
            Some(&client),
            Transfer::Online {
                check_connection: true,
            },
            || false,
        )
        .unwrap();
        assert!(result.sync == SyncState::Offline && !result.attempted_online);
        let reopened = WorkingFile::load(&path).unwrap();
        assert_eq!(
            reopened.prepared.as_ref().unwrap().request().request_id,
            result.file.prepared.as_ref().unwrap().request().request_id
        );
    }

    #[test]
    fn reconnect_uploads_the_reopened_draft_after_recording_the_exact_request() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reconnect.ridgecast-online");
        let mut file = working_file();
        file.write_new(&path).unwrap();
        let mut edited = (*file.local).clone();
        edited.nodes[0].name = "Offline rename".into();
        save_work(
            file,
            &path,
            Arc::new(edited),
            7,
            None,
            Transfer::Local(SyncState::Offline),
            || false,
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let checkpoint_path = path.clone();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("Could not receive the sync request: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with("POST /v1/networks/") && line.contains("/save "));
            let mut length = None;
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).unwrap() != 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut body = vec![0; length.unwrap()];
            reader.read_exact(&mut body).unwrap();
            let durable = WorkingFile::load(&checkpoint_path).unwrap();
            let saved_request = durable.prepared.unwrap();
            let posted: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                posted["request_id"].as_str().unwrap(),
                saved_request.request().request_id
            );
            assert_eq!(durable.local.nodes[0].name, "Offline rename");
            let reply =
                r#"{"rows":[{"id":1,"revision":2}],"metadata_revision":1,"next_node_id":2}"#;
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
        });
        let file = WorkingFile::load(&path).unwrap();
        let client = file
            .connection
            .client(None)
            .unwrap()
            .unwrap()
            .on_test_loopback(address);
        let local = file.local.clone();
        let outcome = save_work(
            file,
            &path,
            local,
            8,
            Some(&client),
            Transfer::Online {
                check_connection: true,
            },
            || true,
        )
        .unwrap();
        server.join().unwrap();
        assert!(outcome.sync == SyncState::InSync && !outcome.pending);
        let confirmed = WorkingFile::load(&path).unwrap();
        assert_eq!(confirmed.snapshot.data.nodes[0].name, "Offline rename");
        assert_eq!(confirmed.snapshot.revisions[0].revision, 2);
        assert!(confirmed.prepared.is_none());
    }

    fn accept_http(listener: &TcpListener) -> (std::net::TcpStream, String, Vec<u8>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("Could not receive the test request: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut first_line = String::new();
        reader.read_line(&mut first_line).unwrap();
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        (reader.into_inner(), first_line, body)
    }

    fn write_http(mut stream: std::net::TcpStream, status: &str, body: &str) {
        write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    }

    fn listener() -> TcpListener {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        listener
    }

    fn two_site_conflict() -> (WorkingFile, Arc<Snapshot>) {
        let mut file = working_file();
        let mut second = file.local.nodes[0].clone();
        second.id = 2;
        second.name = "Valley".into();
        let baseline = Arc::make_mut(&mut file.snapshot);
        baseline.data.nodes.push(second.clone());
        baseline.revisions.push(RowRevision { id: 2, revision: 1 });
        baseline.next_node_id = 3;
        let mut host = baseline.clone();
        host.data.nodes[0].name = "Host moved Hilltop".into();
        host.revisions[0].revision = 2;
        second.name = "My Valley edit".into();
        second.coverage_range_m = Some(3100.0);
        let local = Arc::make_mut(&mut file.local);
        local.nodes = vec![second];
        local.next_node_id = 3;
        pause_upload(&mut file, false);
        (file, Arc::new(host))
    }

    #[test]
    fn approved_unrelated_edit_uploads_while_the_opposed_deletion_survives_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("partial.ridgecast-online");
        let (mut file, host) = two_site_conflict();
        file.write_new(&path).unwrap();
        let listener = listener();
        let client = file
            .connection
            .client(None)
            .unwrap()
            .unwrap()
            .on_test_loopback(listener.local_addr().unwrap());
        let first = Preview::build(&file, host.clone()).unwrap();
        let deletion = &first.sites[0];
        assert!(deletion.opposed && deletion.mine.is_none());
        assert_eq!(deletion.prior.as_ref().unwrap().name, "Hilltop");
        assert_eq!(deletion.host.as_ref().unwrap().name, "Host moved Hilltop");
        assert!(!first.sites[1].opposed);
        let mut staged = first
            .apply(
                file,
                &Selection {
                    include_unopposed: true,
                    ..Default::default()
                },
                client.receipt_scope(),
            )
            .unwrap();
        staged.replace(&path).unwrap();

        let server = std::thread::spawn(move || {
            let (stream, request, body) = accept_http(&listener);
            assert!(request.starts_with("POST "));
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["changes"].as_array().unwrap().len(), 1);
            assert_eq!(body["changes"][0]["node"]["id"], 2);
            assert_eq!(body["changes"][0]["revision"], 1);
            write_http(
                stream,
                "200 OK",
                r#"{"rows":[{"id":2,"revision":2}],"metadata_revision":1,"next_node_id":3}"#,
            );
        });
        let staged = WorkingFile::load(&path).unwrap();
        let local = staged.local.clone();
        let saved = save_work(
            staged,
            &path,
            local,
            7,
            Some(&client),
            Transfer::Online {
                check_connection: false,
            },
            || true,
        )
        .unwrap();
        server.join().unwrap();
        assert!(saved.sync == SyncState::Conflict && saved.pending);
        let reopened = WorkingFile::load(&path).unwrap();
        assert!(reopened.sync_blocked && reopened.prepared.is_none());
        assert_eq!(reopened.local.nodes[0].id, 2);
        assert_eq!(reopened.local.nodes[0].coverage_range_m, Some(3100.0));
        let second = Preview::build(&reopened, reopened.snapshot.clone()).unwrap();
        assert_eq!(second.sites.len(), 1);
        assert!(second.sites[0].opposed);
        assert_eq!(second.sites[0].prior.as_ref().unwrap().name, "Hilltop");
        let selected = Selection {
            sites: [(1, Choice::Mine)].into(),
            ..Default::default()
        };
        let resolved = second
            .apply(reopened, &selected, client.receipt_scope())
            .unwrap();
        assert!(matches!(
            resolved.prepared.unwrap().request().changes.as_slice(),
            [NodeChange::Delete { id: 1, revision: 2 }]
        ));
    }

    #[test]
    fn a_second_race_preserves_the_approved_and_unresolved_edits_for_another_review() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("second-race.ridgecast-online");
        let (mut file, host) = two_site_conflict();
        file.write_new(&path).unwrap();
        let listener = listener();
        let client = file
            .connection
            .client(None)
            .unwrap()
            .unwrap()
            .on_test_loopback(listener.local_addr().unwrap());
        let first = Preview::build(&file, host.clone()).unwrap();
        let mut staged = first
            .apply(
                file,
                &Selection {
                    include_unopposed: true,
                    ..Default::default()
                },
                client.receipt_scope(),
            )
            .unwrap();
        staged.replace(&path).unwrap();
        let initial_request = staged
            .prepared
            .as_ref()
            .unwrap()
            .request()
            .request_id
            .clone();
        let mut changed_host = (*host).clone();
        changed_host.data.nodes[1].name = "Other editor raced".into();
        changed_host.revisions[1].revision = 2;
        let host_reply = serde_json::to_string(&changed_host).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, request, _) = accept_http(&listener);
            assert!(request.starts_with("POST "));
            write_http(stream, "409 Conflict", r#"{"error":"node_conflict"}"#);
            let (stream, request, _) = accept_http(&listener);
            assert!(request.starts_with("GET "));
            write_http(stream, "200 OK", &host_reply);
        });
        let local = staged.local.clone();
        let saved = save_work(
            staged,
            &path,
            local,
            7,
            Some(&client),
            Transfer::Online {
                check_connection: false,
            },
            || true,
        )
        .unwrap();
        server.join().unwrap();
        assert!(saved.sync == SyncState::Conflict);
        let reopened = WorkingFile::load(&path).unwrap();
        assert_eq!(reopened.local.nodes[0].name, "My Valley edit");
        let next = Preview::build(&reopened, Arc::new(changed_host)).unwrap();
        assert!(next.sites.iter().all(|site| site.opposed));
        let selected = Selection {
            sites: [(2, Choice::Mine)].into(),
            ..Default::default()
        };
        let resolved = next
            .apply(reopened, &selected, client.receipt_scope())
            .unwrap();
        let prepared = resolved.prepared.as_ref().unwrap().request();
        assert_ne!(prepared.request_id, initial_request);
        assert!(matches!(
            prepared.changes.as_slice(),
            [NodeChange::Update { revision: 2, .. }]
        ));
    }

    #[test]
    fn a_lost_acknowledgement_resends_the_exact_checkpointed_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lost-ack.ridgecast-online");
        let mut file = working_file();
        file.write_new(&path).unwrap();
        let listener = listener();
        let client = file
            .connection
            .client(None)
            .unwrap()
            .unwrap()
            .on_test_loopback(listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, method, sent) = accept_http(&listener);
            assert!(method.starts_with("POST "));
            drop(stream);
            let (stream, method, retry) = accept_http(&listener);
            assert!(method.starts_with("POST "));
            assert_eq!(sent, retry);
            write_http(
                stream,
                "200 OK",
                r#"{"rows":[{"id":1,"revision":2}],"metadata_revision":1,"next_node_id":2}"#,
            );
        });
        let mut edited = (*file.local).clone();
        edited.nodes[0].name = "My unconfirmed edit".into();
        let first = save_work(
            file,
            &path,
            Arc::new(edited),
            7,
            Some(&client),
            Transfer::Online {
                check_connection: false,
            },
            || true,
        )
        .unwrap();
        assert!(first.sync == SyncState::Offline && first.pending && !first.file.sync_blocked);
        let reopened = WorkingFile::load(&path).unwrap();
        let local = reopened.local.clone();
        let second = save_work(
            reopened,
            &path,
            local,
            8,
            Some(&client),
            Transfer::Online {
                check_connection: true,
            },
            || true,
        )
        .unwrap();
        server.join().unwrap();
        assert!(second.sync == SyncState::InSync && !second.pending);
        assert_eq!(
            second.file.snapshot.data.nodes[0].name,
            "My unconfirmed edit"
        );
    }

    #[test]
    fn a_rotated_publisher_cannot_send_an_upload_under_a_different_receipt_scope() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("token-rotation.ridgecast-online");
        let mut file = working_file();
        Arc::make_mut(&mut file.snapshot).access = Access::Publisher;
        file.connection =
            WorkingConnection::for_publisher(file.connection.origin(), &file.snapshot.id).unwrap();
        let old = OnlineClient::for_publisher(file.connection.origin(), &"cd".repeat(32)).unwrap();
        let rotated =
            OnlineClient::for_publisher(file.connection.origin(), &"ef".repeat(32)).unwrap();
        file.write_new(&path).unwrap();
        let mut edited = (*file.local).clone();
        edited.nodes[0].name = "My unconfirmed edit".into();
        let first = save_work(
            file,
            &path,
            Arc::new(edited),
            7,
            Some(&old),
            Transfer::Online {
                check_connection: false,
            },
            || false,
        )
        .unwrap();
        let original_request = first.file.prepared.unwrap().request().request_id.clone();
        let mut reopened = WorkingFile::load(&path).unwrap();
        // The user changed the site back while the outcome of the older save was unknown.
        Arc::make_mut(&mut reopened.local).nodes[0].name = "Hilltop".into();
        let local = reopened.local.clone();
        let second = save_work(
            reopened,
            &path,
            local,
            8,
            Some(&rotated),
            Transfer::Online {
                check_connection: true,
            },
            || panic!("The old request cannot be sent with a new credential"),
        )
        .unwrap();
        assert!(second.sync == SyncState::Conflict);
        let reopened = WorkingFile::load(&path).unwrap();
        assert!(reopened.sync_blocked && reopened.recovery.as_ref().unwrap().unknown_outcome);
        assert_eq!(
            reopened.prepared.as_ref().unwrap().request().request_id,
            original_request
        );
        let mut host = (*reopened.snapshot).clone();
        host.data.nodes[0].name = "My unconfirmed edit".into();
        host.revisions[0].revision = 2;
        let preview = Preview::build(&reopened, Arc::new(host)).unwrap();
        assert!(preview.sites[0].opposed);
        assert_eq!(preview.sites[0].mine.as_ref().unwrap().name, "Hilltop");
        let unapproved = preview
            .apply(
                reopened,
                &Selection {
                    include_unopposed: true,
                    ..Default::default()
                },
                rotated.receipt_scope(),
            )
            .unwrap();
        assert!(unapproved.sync_blocked && unapproved.prepared.is_none());
    }

    #[test]
    fn dropping_a_colliding_creation_does_not_retarget_retained_site_or_system_aims() {
        for settings in [false, true] {
            let mut file = working_file();
            Arc::make_mut(&mut file.snapshot).access = Access::Publisher;
            let mut host = (*file.snapshot).clone();
            let mut draft_site = host.data.nodes[0].clone();
            draft_site.id = 2;
            draft_site.name = "My target".into();
            let mut host_site = draft_site.clone();
            host_site.name = "Unrelated host site".into();
            host.data.nodes.push(host_site);
            host.revisions.push(RowRevision { id: 2, revision: 1 });
            host.next_node_id = 3;
            let local = Arc::make_mut(&mut file.local);
            local.nodes.push(draft_site);
            local.next_node_id = 3;
            if settings {
                local.systems.insert(
                    "radio".into(),
                    crate::graph::models::SystemProfile {
                        id: "radio".into(),
                        name: "Draft radio".into(),
                        antenna_azimuth_target_id: Some(2),
                        ..Default::default()
                    },
                );
            } else {
                local.nodes[0].antenna_azimuth_target_id = Some(2);
            }
            pause_upload(&mut file, false);
            let preview = Preview::build(&file, Arc::new(host)).unwrap();
            let only_discard = Selection {
                sites: [(2, Choice::Host)].into(),
                ..Default::default()
            };
            assert!(matches!(
                preview.apply(file.clone(), &only_discard, [0; 32]),
                Err(OnlineError::InvalidProfile(_))
            ));
            let keep_site = Selection {
                sites: [(2, Choice::Mine)].into(),
                ..Default::default()
            };
            let saved = preview.apply(file, &keep_site, [0; 32]).unwrap();
            assert_eq!(
                saved
                    .local
                    .nodes
                    .iter()
                    .find(|site| site.id == 2)
                    .unwrap()
                    .name,
                "Unrelated host site"
            );
            assert_eq!(
                saved
                    .local
                    .nodes
                    .iter()
                    .find(|site| site.id == 3)
                    .unwrap()
                    .name,
                "My target"
            );
            let target = if settings {
                saved.local.systems["radio"].antenna_azimuth_target_id
            } else {
                saved.local.nodes[0].antenna_azimuth_target_id
            };
            assert_eq!(target, Some(3));
        }
    }

    #[test]
    fn restored_host_ids_do_not_inherit_local_settings_from_different_sites() {
        use crate::analysis::assumptions::DirectedLinkAssumption;
        use crate::analysis::facilities::{Facility, FacilityServiceMode};
        use crate::coverage_workspace::CoverageWorkspace;

        let (mut file, _) = two_site_conflict();
        let mut local = file.snapshot.data.clone().into_mesh_state(3);
        local.nodes[0].name = "My retired site".into();
        local.nodes[0].coverage_range_m = Some(5000.0);
        local.nodes[1].coverage_range_m = Some(3200.0);
        local.config.coverage_workspace = Some(CoverageWorkspace {
            selected_nodes: vec![1, 2],
            selection_order: vec![2, 1],
            opacity: 0.4,
            ..Default::default()
        });
        local.config.directed_link_assumptions = Arc::new(vec![DirectedLinkAssumption {
            source_id: 1,
            target_id: 2,
            ..Default::default()
        }]);
        local.config.facilities = Some(Arc::new(vec![
            Facility {
                id: "retired".into(),
                name: "Retired facility".into(),
                lat: 1.0,
                lon: 1.0,
                service: FacilityServiceMode::GraphNode { node_id: 1 },
            },
            Facility {
                id: "matched".into(),
                name: "Matched facility".into(),
                lat: 2.0,
                lon: 2.0,
                service: FacilityServiceMode::GraphNode { node_id: 2 },
            },
        ]));
        file.local = Arc::new(local);
        let mut host = (*file.snapshot).clone();
        host.epoch = "ef".repeat(32);
        host.data.nodes[0].name = "Host restores a different site at ID 1".into();
        let preview = Preview::build(&file, Arc::new(host)).unwrap();
        let staged = preview
            .apply(
                file,
                &Selection {
                    sites: [(1, Choice::Host)].into(),
                    ..Default::default()
                },
                [0; 32],
            )
            .unwrap();
        assert!(staged.local.nodes[0].coverage_range_m.is_none());
        assert_eq!(staged.local.nodes[1].coverage_range_m, Some(3200.0));
        assert!(staged.local.config.directed_link_assumptions.is_empty());
        let coverage = staged.local.config.coverage_workspace.as_ref().unwrap();
        assert_eq!(coverage.selected_nodes, [2]);
        assert_eq!(coverage.selection_order, [2]);
        assert_eq!(coverage.opacity, 0.4);
        let facilities = staged.local.config.facilities.as_ref().unwrap();
        assert_eq!(facilities.len(), 1);
        assert_eq!(facilities[0].id, "matched");
    }

    #[test]
    fn restoring_changed_target_cannot_retarget_a_retained_antenna() {
        let (mut file, _) = two_site_conflict();
        let mut local = file.snapshot.data.clone().into_mesh_state(3);
        local.nodes[1].antenna_azimuth_target_id = Some(1);
        file.local = Arc::new(local);
        let mut host = (*file.snapshot).clone();
        host.epoch = "ef".repeat(32);
        host.data.nodes[0].name = "Unrelated site using old ID".into();
        let preview = Preview::build(&file, Arc::new(host)).unwrap();
        assert!(preview.sites[0].aim_identity_conflict);
        let select_mine = Selection {
            sites: [(2, Choice::Mine)].into(),
            ..Default::default()
        };
        assert!(matches!(
            preview.apply(file.clone(), &select_mine, [0; 32]),
            Err(OnlineError::InvalidProfile(_))
        ));
        let select_host = Selection {
            sites: [(2, Choice::Host)].into(),
            ..Default::default()
        };
        let safe = preview.apply(file, &select_host, [0; 32]).unwrap();
        assert!(safe.local.nodes[1].antenna_azimuth_target_id.is_none());
    }
}
