use super::*;

impl RidgeCastApp {
    pub(crate) fn add_recent_network<P: AsRef<std::path::Path>>(&mut self, path: P) {
        let path = path.as_ref();
        let recent = self
            .recent_networks
            .iter()
            .find(|entry| entry.path() == path)
            .cloned()
            .unwrap_or_else(|| crate::config::RecentNetwork::Path(path.to_path_buf()));
        self.record_recent_network(recent);
    }

    pub(crate) fn record_recent_network(&mut self, recent: crate::config::RecentNetwork) {
        if self.recent_networks.first() == Some(&recent) {
            return;
        }
        self.recent_networks
            .retain(|entry| entry.path() != recent.path());
        self.recent_networks.insert(0, recent);
        // Most-recent-first list, capped at 15 entries.
        self.recent_networks.truncate(15);
        self.save_recent_networks();
    }

    pub(super) fn save_recent_networks(&mut self) {
        let recent_networks = self.recent_networks.clone();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::RecentNetworks,
            &RECENT_NETWORKS_SAVE,
            move || crate::app::config::save_recent_networks(&recent_networks),
        );
    }

    /// Marks an authored edit; the document observer captures recovery on a worker.
    /// Explicit Save is handled separately and never writes implicit defaults. Nothing is written
    /// here; it only marks the document changed and copies coverage settings into the config.
    pub(crate) fn save_network(&mut self) {
        self.network_document.changed();
        self.document_save.mark_changed();
        self.mesh.config.coverage_workspace = Some(self.coverage_workspace());
        self.mesh.config.coverage_range_m = self.coverage_settings.range_m;
        self.mesh.config.coverage_hex_resolution_m = self.coverage_settings.hex_resolution_m;
    }

    /// Imports node positions from a Radio Mobile coverage export on a worker.
    ///
    /// Reads comma-separated `name,lat,lon` lines and silently skips any line that does not
    /// parse or has out-of-range coordinates. Each node gets fixed default radio values (20 dBm,
    /// -90 dBm sensitivity, 5 dBi, 6 m AGL, 2 dB loss); the file's own RF fields are ignored.
    /// For full Radio Mobile network imports see `import_rm_units_async`.
    pub(crate) fn import_radio_mobile(
        &mut self,
        path: &std::path::Path,
        groups: crate::app::FileImportGroups,
        completion: crate::app::file_commands::FileCommandCompletion,
    ) {
        if self.is_online_network() {
            return;
        }
        let tx = self.io_tx.clone();
        let path = path.to_path_buf();
        let epoch = self.network_document.epoch;

        std::thread::spawn(move || {
            let _completion = completion;
            let start_time = std::time::Instant::now();
            if let Ok(contents) = std::fs::read_to_string(&path) {
                let new_nodes = crate::graph::site_list::parse(&contents);

                if let Some(tx) = tx {
                    let _ = tx.send(crate::app::IoMessage::NodesImported(
                        start_time.elapsed(),
                        new_nodes,
                        epoch,
                        groups,
                    ));
                }
            } else {
                if let Some(tx) = tx {
                    let _ = tx.send(crate::app::IoMessage::ImportError(format!(
                        "Could not read {:?}",
                        path
                    )));
                }
            }
        });
    }
}
