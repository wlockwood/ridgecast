use super::*;

impl RidgeCastApp {
    /// Reads and parses a network file on a worker, reporting `NetworkLoaded` or
    /// `NetworkLoadFailed`. Each call supersedes earlier loads: `begin_load` issues the request
    /// token the UI uses to ignore stale replies, and `load_cancel` lets the worker bail early.
    pub(crate) fn load_network_async(&mut self, path: std::path::PathBuf, remember: bool) {
        let Some(tx) = self.io_tx.clone() else {
            return;
        };
        let request = self.network_document.begin_load();
        let cancel = self.network_document.load_cancel.clone();
        std::thread::spawn(move || {
            let started_at = std::time::Instant::now();
            match crate::network_file::read_network_versioned(
                &path,
                &cancel,
                &crate::path_safety::refuse_remote_reference,
            ) {
                Ok((mesh, migrated, disk_revision)) => {
                    let baseline = crate::app::network_document::loaded_document_baseline(&mesh);
                    let _ = tx.send(crate::app::IoMessage::NetworkLoaded(Box::new(
                        crate::app::LoadedNetwork {
                            requested_path: path.clone(),
                            disk_revision,
                            duration: started_at.elapsed(),
                            path: crate::app::network_document::absolute_network_path(path),
                            mesh,
                            baseline,
                            remember,
                            migrated,
                            request,
                        },
                    )));
                }
                Err(error) => {
                    let _ = tx.send(crate::app::IoMessage::NetworkLoadFailed(request, error));
                }
            }
        });
    }

    /// Reopens whatever network the previous run had open.
    ///
    /// Selection, existence checks and parsing all happen on the worker: the
    /// remembered list can name files on slow or disconnected volumes.
    pub(super) fn load_startup_network_async(&mut self) {
        let Some(tx) = self.io_tx.clone() else {
            return;
        };
        let request = self.network_document.begin_load();
        let cancel = self.network_document.load_cancel.clone();
        let recent: Vec<_> = self
            .recent_networks
            .iter()
            .map(|entry| entry.path().to_path_buf())
            .collect();
        std::thread::spawn(move || {
            let started_at = std::time::Instant::now();
            let legacy = [
                std::path::PathBuf::from("network.yaml"),
                std::path::PathBuf::from("network.json"),
            ];
            match crate::app::legacy_network::load_startup(&recent, &legacy, &cancel) {
                Ok(Some((path, mesh, migrated, disk_revision))) => {
                    let baseline = crate::app::network_document::loaded_document_baseline(&mesh);
                    let _ = tx.send(crate::app::IoMessage::NetworkLoaded(Box::new(
                        crate::app::LoadedNetwork {
                            requested_path: path.clone(),
                            disk_revision,
                            duration: started_at.elapsed(),
                            path: crate::app::network_document::absolute_network_path(path),
                            mesh,
                            baseline,
                            remember: true,
                            migrated,
                            request,
                        },
                    )));
                    return;
                }
                Err(error) => {
                    let _ = tx.send(crate::app::IoMessage::NetworkLoadFailed(request, error));
                    return;
                }
                Ok(None) => {}
            }
            let _ = tx.send(crate::app::IoMessage::StartupNetworkLoadFinished(request));
        });
    }

    /// Merges another saved RidgeCast network into the one already open.
    ///
    /// Reading, parsing and merging all happen on a worker thread against a
    /// snapshot of the open network, so a large file cannot stall the UI. The
    /// UI thread only swaps the merged network in.
    pub(crate) fn import_network_file_async(
        &self,
        path: std::path::PathBuf,
        completion: crate::app::file_commands::FileCommandCompletion,
    ) {
        if self.is_online_network() {
            return;
        }
        let Some(tx) = self.io_tx.clone() else {
            return;
        };
        let group_target = self.imports.file_import_group_target.clone();
        let capture = self.capture_document();
        let revision = self.network_document.authored_revision();
        let epoch = self.network_document.epoch;
        std::thread::spawn(move || {
            let _completion = completion;
            let started_at = std::time::Instant::now();
            match crate::network_file::read_network_file(&path) {
                Ok((incoming, _migrated)) => {
                    let mut mesh = MeshNetwork::from_state((*capture.authored_state()).clone());
                    let result = match crate::graph::network_merge::merge_network(
                        &mut mesh,
                        incoming.to_state(),
                    ) {
                        Ok(result) => result,
                        Err(error) => {
                            let _ = tx.send(crate::app::IoMessage::ImportError(error));
                            return;
                        }
                    };
                    mesh.assign_import_groups(&result.added_node_ids, &group_target);
                    let _ = tx.send(crate::app::IoMessage::NetworkMerged(
                        started_at.elapsed(),
                        path,
                        mesh,
                        result,
                        epoch,
                        revision,
                    ));
                }
                Err(error) => {
                    let _ = tx.send(crate::app::IoMessage::ImportError(error));
                }
            }
        });
    }

    /// Imports a Radio Mobile export into a copy of the open network on a worker. The result
    /// carries the document epoch and revision it was based on so the UI can reject it if the
    /// network was edited meanwhile. `completion` releases the file-command busy gate on drop.
    pub(crate) fn import_rm_units_async(
        &self,
        path: std::path::PathBuf,
        groups: crate::app::FileImportGroups,
        completion: crate::app::file_commands::FileCommandCompletion,
    ) {
        if self.is_online_network() {
            return;
        }
        let Some(tx) = self.io_tx.clone() else {
            return;
        };
        let capture = self.capture_document();
        let revision = self.network_document.authored_revision();
        let epoch = self.network_document.epoch;
        std::thread::spawn(move || {
            let _completion = completion;
            let started_at = std::time::Instant::now();
            let mut mesh = MeshNetwork::from_state((*capture.authored_state()).clone());
            match crate::graph::rm_import::import_rm_network(&path, &mut mesh) {
                Ok(result) => {
                    mesh.assign_import_groups(&result.added_node_ids, &groups.target);
                    let _ = tx.send(crate::app::IoMessage::RadioMobileImported(
                        started_at.elapsed(),
                        mesh,
                        result,
                        epoch,
                        revision,
                        groups,
                    ));
                }
                Err(error) => {
                    let _ = tx.send(crate::app::IoMessage::ImportError(format!(
                        "Could not import Radio Mobile export {}: {error}",
                        path.display()
                    )));
                }
            }
        });
    }

    /// Writes the current links to CSV on a worker, from a snapshot taken now. Failures are
    /// reported through `ImportError`, which the UI shows as a general error dialog.
    pub(crate) fn export_links_csv_async(
        &self,
        path: std::path::PathBuf,
        completion: crate::app::file_commands::FileCommandCompletion,
    ) {
        let Some(tx) = self.io_tx.clone() else {
            return;
        };
        let mesh = self.mesh.analysis_source_snapshot();
        std::thread::spawn(move || {
            let _completion = completion;
            let outcome = crate::graph::link_csv::write_links_csv(&path, mesh.links());
            match outcome {
                Ok(_) => {
                    let _ = tx.send(crate::app::IoMessage::LinksExported(path));
                }
                Err(error) => {
                    let _ = tx.send(crate::app::IoMessage::ImportError(error));
                }
            }
        });
    }
}
