//! Opening and creating networks with a portable administrator file.

use super::publisher::PublisherCredential;
use super::{
    Job, MeshNetwork, NetworkLoadRequest, OnlineClient, OnlineError, OwnerFile, Reply,
    RidgeCastApp, SharedData, WorkingConnection, WorkingFile, ui, working_session,
};
use crate::app::document_save::DocumentCapture;
use egui::Context;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use zeroize::Zeroizing;

#[derive(Clone)]
pub(crate) struct OwnerCreation {
    file: OwnerFile,
    path: PathBuf,
    credential: PublisherCredential,
    retry: bool,
}

struct OwnerRequest {
    origin: String,
    title: String,
    token: Zeroizing<String>,
    retry: Option<(OwnerFile, PathBuf)>,
    source: Option<(DocumentCapture, BTreeSet<String>)>,
}

impl RidgeCastApp {
    pub(crate) fn request_open_owner_file(&mut self, ctx: &Context, path: PathBuf) {
        if self.online_networks.is_busy()
            || self.network_document.transition.is_some()
            || self.network_document.loading
        {
            return;
        }
        self.online_networks.status = None;
        self.online_networks.spawn(
            ctx,
            self.network_document.epoch,
            Job::ReadOwner,
            move || match OwnerFile::load(&path) {
                Ok(file) if file.is_unpublished() => Reply::Failed(OnlineError::NetworkUnpublished),
                Ok(file) => Reply::OwnerSelected(file, path),
                Err(OnlineError::InvalidOwnerFile) => match WorkingFile::load(&path) {
                    Ok(file) => Reply::WorkingSelected(Box::new(file), path),
                    Err(error) => Reply::Failed(error),
                },
                Err(error) => Reply::Failed(error),
            },
        );
    }

    pub(super) fn request_create_online_network(
        &mut self,
        ctx: &Context,
        origin: String,
        title: String,
        token: Zeroizing<String>,
        retry: Option<(OwnerFile, PathBuf)>,
    ) {
        self.request_owned_network(
            ctx,
            OwnerRequest {
                origin,
                title,
                token,
                retry,
                source: None,
            },
        );
    }

    pub(super) fn request_publish_with_admin_file(
        &mut self,
        ctx: &Context,
        origin: String,
        title: String,
        token: Zeroizing<String>,
        included_fields: BTreeSet<String>,
    ) {
        let source = Some((self.capture_document(), included_fields));
        self.request_owned_network(
            ctx,
            OwnerRequest {
                origin,
                title,
                token,
                retry: None,
                source,
            },
        );
    }

    fn request_owned_network(&mut self, ctx: &Context, request: OwnerRequest) {
        if !self.start_online_action() {
            return;
        }
        let OwnerRequest {
            origin,
            title,
            token,
            retry,
            source,
        } = request;
        let session = self.online_networks.publisher.clone();
        self.online_networks.spawn(
            ctx,
            self.network_document.epoch,
            Job::OwnerPath,
            move || {
                let credential = match PublisherCredential::resolve(&origin, token, session) {
                    Ok(credential) => credential,
                    Err(error) => return Reply::Failed(error),
                };
                if let Some((file, path)) = retry {
                    if !file.is_pending() || file.origin() != origin {
                        return Reply::Failed(OnlineError::InvalidOwnerFile);
                    }
                    return Reply::OwnerPath(Box::new(OwnerCreation {
                        file,
                        path,
                        credential,
                        retry: true,
                    }));
                }
                let file = OwnerFile::new(&origin, &title).and_then(|file| {
                    let Some((capture, fields)) = source else {
                        return Ok(file);
                    };
                    let mut mesh = MeshNetwork::from_state((*capture.authored_state()).clone());
                    // This publication has new IDs. Allocate them in order so the saved
                    // draft stays within a new host network's allocation window.
                    mesh.compact_node_ids();
                    let mut data = SharedData::capture_for_publication(&mesh.to_state())?;
                    super::ui::filter_publish_attributes(&mut data, &fields);
                    file.with_initial_sites(data)
                });
                let file = match file {
                    Ok(file) => file,
                    Err(error) => return Reply::Failed(error),
                };
                let selected = pollster::block_on(
                    rfd::AsyncFileDialog::new()
                        .set_title("Save Private Network Admin File")
                        .set_file_name(format!("network.{}", OwnerFile::EXTENSION))
                        .add_filter("RidgeCast Online Network", &[OwnerFile::EXTENSION])
                        .save_file(),
                );
                let Some(selected) = selected else {
                    return Reply::Cancelled;
                };
                let path = selected.path();
                let path = if path.extension().is_none() {
                    path.with_extension(OwnerFile::EXTENSION)
                } else {
                    path.to_path_buf()
                };
                Reply::OwnerPath(Box::new(OwnerCreation {
                    file,
                    path,
                    credential,
                    retry: false,
                }))
            },
        );
    }

    pub(super) fn start_owner_creation(
        &mut self,
        ctx: &Context,
        request: NetworkLoadRequest,
        creation: OwnerCreation,
    ) {
        self.online_networks.dialog = Some(ui::Dialog::opening_owner());
        let cancel = self.network_document.load_cancel.clone();
        self.online_networks.spawn(
            ctx,
            self.network_document.epoch,
            Job::Create { request },
            move || create_owner_network(creation, &cancel),
        );
    }
}

fn create_owner_network(creation: OwnerCreation, cancel: &AtomicBool) -> Reply {
    let OwnerCreation {
        file,
        path,
        credential,
        retry,
    } = creation;
    if retry {
        match OwnerFile::load(&path) {
            Ok(saved) if !file.same_details(&saved) => {
                return Reply::OwnerCreateFailed {
                    error: OnlineError::OwnerFileChanged,
                    saved: None,
                };
            }
            Ok(saved) if !saved.is_pending() => {
                return open_owner_file(saved, path, cancel);
            }
            Ok(_) => {}
            Err(error) => return Reply::OwnerCreateFailed { error, saved: None },
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Reply::Cancelled;
    }
    if !retry && let Err(error) = file.write_new(&path) {
        return Reply::OwnerCreateFailed { error, saved: None };
    }
    if cancel.load(Ordering::Relaxed) {
        return Reply::Cancelled;
    }
    if let Err(error) = credential.client.create_owned(&file) {
        if error == OnlineError::NetworkUnpublished {
            let mut file = file;
            let _ = file.mark_unpublished(&path);
            return Reply::OwnerCreateFailed { error, saved: None };
        }
        return Reply::OwnerCreateFailed {
            error,
            saved: Some((file, path)),
        };
    }
    let session = credential.remember_verified();
    Reply::OwnerCreated(session, Box::new(open_owner_file(file, path, cancel)))
}

pub(super) fn open_owner_file(file: OwnerFile, path: PathBuf, cancel: &AtomicBool) -> Reply {
    let mut file = match OwnerFile::load(&path) {
        Ok(disk) if file.same_details(&disk) => disk,
        Ok(_) => return Reply::Failed(OnlineError::OwnerFileChanged),
        Err(error) => return Reply::Failed(error),
    };
    if cancel.load(Ordering::Relaxed) {
        return Reply::Cancelled;
    }
    let result = OnlineClient::for_admin(&file)
        .and_then(|admin| admin.open(file.id()).map(|snapshot| (admin, snapshot)));
    if cancel.load(Ordering::Relaxed) {
        return Reply::Cancelled;
    }
    match result {
        Ok((client, snapshot)) => {
            if file.is_pending()
                && let Err(error) = file.mark_active(&path)
            {
                return Reply::Failed(error);
            }
            let mut state = snapshot.data.clone().into_mesh_state(snapshot.next_node_id);
            let mut notice = None;
            let mut needs_review = false;
            if let Some(sites) = file.initial_sites() {
                let next_id = sites
                    .nodes
                    .iter()
                    .map(|site| site.id.saturating_add(1))
                    .max()
                    .unwrap_or(snapshot.next_node_id)
                    .max(snapshot.next_node_id);
                state = sites.clone().into_mesh_state(next_id);
                needs_review = !snapshot.data.nodes.is_empty()
                    || snapshot.metadata_revision != 1
                    || snapshot.next_node_id > 1;
                if needs_review {
                    notice = Some("The host already has changes. RidgeCast kept the saved publication draft. Use Review Sync Conflict to compare it with the host before uploading.".to_owned());
                }
            }
            let connection = WorkingConnection::for_admin(file.clone());
            let mut working = working_session::new_file(connection, snapshot, state);
            working.sync_blocked = needs_review;
            match working.upgrade(&path, &file) {
                Ok(()) => {
                    let mut opened =
                        working_session::open_file(working, path, Some(client), true, false);
                    opened.credential_notice = notice;
                    Reply::Opened(Box::new(opened))
                }
                Err(error) => Reply::Failed(error),
            }
        }
        Err(OnlineError::Denied) if file.is_pending() => Reply::ResumeOwner(file, path),
        Err(error) => Reply::Failed(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creation(file: OwnerFile, path: PathBuf, retry: bool) -> OwnerCreation {
        let credential =
            PublisherCredential::resolve(file.origin(), Zeroizing::new("a".repeat(64)), None)
                .unwrap();
        OwnerCreation {
            file,
            path,
            credential,
            retry,
        }
    }

    #[test]
    fn new_owner_creation_stops_when_the_destination_already_exists() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("network.ridgecast-online");
        std::fs::write(&path, "existing file").unwrap();
        let file = OwnerFile::new("https://example.test", "Test network").unwrap();
        let reply =
            create_owner_network(creation(file, path.clone(), false), &AtomicBool::new(false));
        assert!(matches!(
            reply,
            Reply::OwnerCreateFailed {
                error: OnlineError::OwnerFileExists,
                saved: None,
            }
        ));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "existing file");
    }

    #[test]
    fn a_changed_pending_file_stops_creation_retry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("network.ridgecast-online");
        let original = OwnerFile::new("https://example.test", "Original").unwrap();
        let replacement = OwnerFile::new("https://example.test", "Replacement").unwrap();
        replacement.write_new(&path).unwrap();
        let reply = create_owner_network(
            creation(original, path.clone(), true),
            &AtomicBool::new(false),
        );
        assert!(matches!(
            reply,
            Reply::OwnerCreateFailed {
                error: OnlineError::OwnerFileChanged,
                saved: None,
            }
        ));
        assert!(replacement.matches(&OwnerFile::load(&path).unwrap()));
    }

    #[test]
    fn a_terminal_update_from_another_window_stops_a_pending_retry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("network.ridgecast-online");
        let pending = OwnerFile::new("https://example.test", "Test network").unwrap();
        pending.write_new(&path).unwrap();
        let mut current = pending.clone();
        current.mark_unpublished(&path).unwrap();

        let reply = create_owner_network(creation(pending, path, true), &AtomicBool::new(false));
        assert!(matches!(
            reply,
            Reply::Failed(OnlineError::NetworkUnpublished)
        ));
    }
}
