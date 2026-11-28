//! Opening and creating networks with a portable administrator file.

use super::{
    DocumentTransition, Job, NetworkLoadRequest, OnlineClient, OnlineError, OnlineTarget, Opened,
    OwnerFile, Reply, RidgeCastApp, Snapshot, loaded_document_baseline, ui,
};
use crate::graph::routing::MeshNetwork;
use egui::Context;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use zeroize::Zeroizing;

#[derive(Clone)]
enum PublisherCredential {
    Typed(Zeroizing<String>),
    Session(OnlineClient),
}

#[derive(Clone)]
pub(crate) struct OwnerCreation {
    file: OwnerFile,
    path: PathBuf,
    credential: PublisherCredential,
    retry: bool,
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
        if !self.start_online_action() {
            return;
        }
        let credential = if token.is_empty() {
            let Some(publisher) = self
                .online_networks
                .publisher
                .as_ref()
                .filter(|publisher| publisher.origin() == origin)
            else {
                self.record_online_error("Enter the publisher token for this host.".into());
                return;
            };
            PublisherCredential::Session(publisher.clone())
        } else {
            PublisherCredential::Typed(token)
        };
        if let Some((file, path)) = retry {
            if !file.is_pending() || file.origin() != origin {
                return;
            }
            self.request_document_transition(
                ctx,
                DocumentTransition::Online(OnlineTarget::Create(Box::new(OwnerCreation {
                    file,
                    path,
                    credential,
                    retry: true,
                }))),
            );
            return;
        }
        self.online_networks.spawn(
            ctx,
            self.network_document.epoch,
            Job::OwnerPath,
            move || {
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
                match OwnerFile::new(&origin, &title) {
                    Ok(file) => Reply::OwnerPath(Box::new(OwnerCreation {
                        file,
                        path,
                        credential,
                        retry: false,
                    })),
                    Err(error) => Reply::Failed(error),
                }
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
    let publisher = match credential {
        PublisherCredential::Session(client) => Ok(client),
        PublisherCredential::Typed(token) => OnlineClient::for_publisher(file.origin(), &token),
    };
    let prepared = publisher.and_then(|publisher| {
        if !retry {
            file.write_new(&path)?;
        }
        Ok(publisher)
    });
    let publisher = match prepared {
        Ok(publisher) => publisher,
        Err(error) => return Reply::OwnerCreateFailed { error, saved: None },
    };
    if cancel.load(Ordering::Relaxed) {
        return Reply::Cancelled;
    }
    if let Err(error) = publisher.create_owned(&file) {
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
    open_owner_file(file, path, cancel)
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
            let warning = mark_owner_file_active(&mut file, &path);
            Reply::Opened(Box::new(open_owned_snapshot(
                client, snapshot, path, warning,
            )))
        }
        Err(OnlineError::Denied) if file.is_pending() => Reply::ResumeOwner(file, path),
        Err(error) => Reply::Failed(error),
    }
}

fn mark_owner_file_active(file: &mut OwnerFile, path: &Path) -> Option<String> {
    if file.is_pending() {
        file.mark_active(path).err().map(|error| {
            format!("The network is open, but RidgeCast could not update its admin file. {error}")
        })
    } else {
        None
    }
}

fn open_owned_snapshot(
    client: OnlineClient,
    snapshot: Snapshot,
    path: PathBuf,
    warning: Option<String>,
) -> Opened {
    let mesh =
        MeshNetwork::from_state(snapshot.data.clone().into_mesh_state(snapshot.next_node_id));
    Opened {
        client,
        snapshot: Arc::new(snapshot),
        baseline: loaded_document_baseline(&mesh),
        local_baseline: None,
        mesh,
        refresh: false,
        owner_path: Some(path),
        owner_file_warning: warning,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creation(file: OwnerFile, path: PathBuf, retry: bool) -> OwnerCreation {
        OwnerCreation {
            file,
            path,
            credential: PublisherCredential::Typed(Zeroizing::new("a".repeat(64))),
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
