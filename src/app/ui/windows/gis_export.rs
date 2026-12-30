use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

impl RidgeCastApp {
    pub(crate) fn show_gis_export_dialog(&mut self, ctx: &egui::Context) {
        // Polled before the visibility check so an export the user started and
        // then closed the dialog on still resolves rather than leaving the next
        // open looking like it is mid-run.
        if let Some(rx) = &self.gis.rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.gis.status = Some(result);
                    self.gis.rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.gis.status = Some(Err("The export worker stopped unexpectedly.".into()));
                    self.gis.rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint();
                }
            }
        }

        if !self.gis.show_gis_export_dialog {
            return;
        }

        let export_running = self.gis.rx.is_some();
        let mut open = self.gis.show_gis_export_dialog;
        let mut close_dialog = false;
        let mut start_export = false;

        window_layout::fit_to_contents(
            egui::Window::new("Export GIS Data")
            .open(&mut open)
            .collapsible(false)
            .default_width(480.0)
            .min_width(400.0),
            ctx,
        )
            .show(ctx, |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::GisExport);
                ui.label("Export coverage overlays and network topology into standard GIS formats.");
                ui.add_space(6.0);

                ui.group(|ui| {
                    ui.label(egui::RichText::new("Export Formats").strong());
                    ui.checkbox(&mut self.gis.options.export_kml, "KML (.kml)")
                        .on_hover_text("Export network nodes, links, and coverage hexes to Keyhole Markup Language (KML).");
                    ui.checkbox(&mut self.gis.options.export_kmz, "KMZ (.kmz)")
                        .on_hover_text("Export a compressed KMZ archive with available network sites, links, and coverage.");
                    ui.checkbox(&mut self.gis.options.export_geojson, "GeoJSON (.geojson)")
                        .on_hover_text("Export GeoJSON FeatureCollections for coverage polygons and network topology.");
                    ui.checkbox(&mut self.gis.options.export_geotiff, "GeoTIFF (.tif)")
                        .on_hover_text("Save calculated coverage as an image with its map position. Choose coverage colors or fade margin values for use in a GIS.");
                });

                if self.gis.options.export_geotiff {
                    ui.add_space(4.0);
                    ui.group(|ui| {
                        ui.label(egui::RichText::new("GeoTIFF Raster Mode").strong());
                        use crate::app::gis_export::GeoTiffRasterMode;
                        for mode in GeoTiffRasterMode::SUPPORTED {
                            let help = match mode {
                                GeoTiffRasterMode::ColorCategories => "Save the coverage colors so the layer looks like the RidgeCast map.",
                                GeoTiffRasterMode::SnrDb => "Save each cell's fade margin in decibels for analysis in a GIS.",
                                GeoTiffRasterMode::RxPowerDbm => "The coverage result stores fade margin and has no received power values.",
                            };
                            ui.radio_value(&mut self.gis.options.geotiff_mode, mode, mode.label())
                                .on_hover_text(help);
                        }
                    });
                }

                ui.add_space(4.0);
                ui.group(|ui| {
                    ui.label(egui::RichText::new("Contents").strong());
                    ui.checkbox(&mut self.gis.options.export_vector_layers, "Include Custom Vector Reference Layers")
                        .on_hover_text("Write the enabled custom vector overlays alongside the network, as a 'Vector Overlays' folder in KML/KMZ and a separate _layers.geojson file.");
                    ui.checkbox(&mut self.gis.options.selection_only, "Export Selected Nodes & Links Only")
                        .on_hover_text("Limit exported nodes and links to the current map selection. Links are kept only when both endpoints are selected. Coverage and vector layers are unaffected.");
                    if self.gis.options.selection_only {
                        ui.label(
                            egui::RichText::new(format!(
                                "{} node(s) currently selected.",
                                self.selection.selected_nodes.len()
                            ))
                            .weak(),
                        );
                    }
                });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("Base Filename:");
                    ui.text_edit_singleline(&mut self.gis.options.base_filename)
                        .on_hover_text("Base filename prefix for generated GIS export files.");
                });

                ui.horizontal(|ui| {
                    ui.label("Output Directory:");
                    let path_str = self.gis.options.output_dir.display().to_string();
                    ui.label(egui::RichText::new(&path_str).monospace());
                    let folder_dialog = egui::Id::new("gis-export-folder");
                    if ui
                        .add_enabled(
                            !crate::app::ui::file_dialog::is_pending(ui.ctx(), folder_dialog),
                            egui::Button::new("Browse..."),
                        ).on_disabled_hover_text("Choose a directory or dismiss the open folder picker.")
                        .on_hover_text("Select folder for exported GIS files")
                        .clicked()
                    {
                        crate::app::ui::file_dialog::request(ui.ctx(), folder_dialog, || {
                            rfd::FileDialog::new().pick_folder()
                        });
                    }
                    if let Some(Some(folder)) = crate::app::ui::file_dialog::take(ui.ctx(), folder_dialog) {
                        self.gis.options.output_dir = folder;
                    }

                });

                ui.add_space(10.0);
                let unavailable = if export_running {
                    Some("An export is already running.")
                } else {
                    self.gis.options.unavailable_reason(!self.coverage_display.cache.is_empty())
                };
                ui.horizontal(|ui| {
                    let export_button = ui
                        .add_enabled(unavailable.is_none(), egui::Button::new("Export"))
                        .on_hover_text("Generate selected GIS export files now")
                        .on_disabled_hover_text(unavailable.unwrap_or_default());
                    if export_button.clicked() {
                        start_export = true;
                    }
                    if ui.button("Close").on_hover_text("Close export dialog").clicked() {
                        close_dialog = true;
                    }
                    if export_running {
                        ui.spinner();
                        ui.label("Writing export files...");
                        if ui.button("Cancel export").on_hover_text("Stop the active export and discard its temporary files. Close only hides this dialog.").clicked() { self.gis.control.cancel(); }
                    }
                });

                if let Some(status) = &self.gis.status {
                    ui.add_space(6.0);
                    match status {
                        Ok(result) => {
                            ui.label(format!("Created {} export file(s).", result.created_files.len()));
                            if !result.skipped_formats.is_empty() {
                                ui.colored_label(ui.visuals().warn_fg_color, format!("Skipped {}.", result.skipped_formats.join(", ")));
                            }
                        }
                        Err(error) => {
                            ui.colored_label(ui.visuals().error_fg_color, format!("Export error: {error}"));
                        }
                    }
                }
            }));

        if start_export {
            self.start_gis_export();
        }

        if close_dialog {
            open = false;
        }
        self.gis.show_gis_export_dialog = open;
    }

    /// Snapshot the project on the UI thread, sharing the coverage allocation
    /// until a worker materializes the export's owned raster and writes files.
    fn start_gis_export(&mut self) {
        let materialize = defer_gis_export_data(
            self.mesh.analysis_source_snapshot(),
            self.coverage_display.cache.clone(),
            self.vectors.overlays.clone(),
            self.selection.selected_nodes.clone(),
        );
        let opts = self.gis.options.clone();

        let (tx, rx) = std::sync::mpsc::channel();
        self.gis.control = Default::default();
        let control = self.gis.control.clone();
        std::thread::spawn(move || {
            let data = materialize();
            let _ = tx.send(crate::app::gis_export::export_gis_data_cancellable(
                &data, &opts, &control,
            ));
        });

        self.gis.rx = Some(rx);
        self.gis.status = None;
    }
}

/// Capture shares the graph, system catalog, overlay geometry and coverage.
/// Node traversal, RF resolution, link copies and coverage copies run only
/// when the worker calls this task. A replaced coverage cache can be moved.
fn defer_gis_export_data(
    mesh: crate::graph::routing::MeshNetwork,
    coverage: std::sync::Arc<Vec<crate::jobs::HexCell>>,
    vector_overlays: Vec<crate::map::vector_layers::VectorOverlay>,
    selected_node_ids: std::collections::HashSet<crate::graph::models::NodeId>,
) -> impl FnOnce() -> crate::app::gis_export::GisExportData + Send {
    move || {
        use crate::app::gis_export::{GisExportData, NodeRfAttributes};
        let nodes: Vec<_> = mesh.nodes().cloned().collect();
        let node_rf = nodes
            .iter()
            .filter_map(|node| {
                mesh.resolve_node(node.id).map(|resolved| {
                    (
                        node.id,
                        NodeRfAttributes {
                            tx_power_dbm: resolved.tx_power_dbm,
                            antenna_gain_dbi: resolved.antenna_gain_dbi,
                            antenna_height_m: resolved.antenna_height_agl,
                        },
                    )
                })
            })
            .collect();
        let links = mesh.links().cloned().collect();
        let frequency_mhz = mesh.frequency_mhz;
        drop(mesh);
        GisExportData {
            nodes,
            links,
            coverage: std::sync::Arc::unwrap_or_clone(coverage),
            vector_overlays,
            selected_node_ids,
            node_rf,
            frequency_mhz,
        }
    }
}

#[cfg(test)]
mod gis_export_snapshot_tests {
    use super::defer_gis_export_data;
    use crate::graph::routing::MeshNetwork;
    use crate::jobs::HexCell;
    use std::sync::{Arc, mpsc};

    fn coverage() -> Arc<Vec<HexCell>> {
        Arc::new(vec![HexCell {
            polygon: vec![(47.0, -122.0), (47.1, -122.1)],
            color_rgba: (1, 2, 3, 255),
            snr_db: 7.0,
            unavailable_offline: false,
            best_unit: None,
        }])
    }

    #[test]
    fn coverage_copy_waits_for_worker_and_preserves_captured_raster() {
        let coverage = coverage();
        let task = defer_gis_export_data(
            MeshNetwork::new(),
            coverage.clone(),
            Vec::new(),
            Default::default(),
        );
        assert_eq!(
            Arc::strong_count(&coverage),
            2,
            "capture must share the raster"
        );
        let (release, held) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            held.recv().unwrap();
            task()
        });
        assert_eq!(
            Arc::strong_count(&coverage),
            2,
            "held worker must not copy coverage"
        );
        release.send(()).unwrap();
        let exported = worker.join().unwrap();
        assert_eq!(Arc::strong_count(&coverage), 1);
        assert_eq!(
            exported.coverage[0].polygon,
            [(47.0, -122.0), (47.1, -122.1)]
        );
        assert_ne!(
            exported.coverage[0].polygon.as_ptr(),
            coverage[0].polygon.as_ptr()
        );
    }

    #[test]
    fn replaced_cache_can_move_into_export_without_copying_polygons() {
        let coverage = coverage();
        let polygon = coverage[0].polygon.as_ptr() as usize;
        let task = defer_gis_export_data(
            MeshNetwork::new(),
            coverage.clone(),
            Vec::new(),
            Default::default(),
        );
        drop(coverage);
        let exported = std::thread::spawn(task).join().unwrap();
        assert_eq!(exported.coverage[0].polygon.as_ptr() as usize, polygon);
        assert_eq!(exported.coverage[0].snr_db, 7.0);
    }

    #[test]
    fn graph_and_rf_materialization_waits_for_worker_and_keeps_snapshot_values() {
        use crate::graph::models::{DirectedLink, NodeProfile};
        let mut mesh = MeshNetwork::new();
        mesh.frequency_mhz = 915.0;
        for id in [1, 2] {
            mesh.add_node(NodeProfile {
                id,
                name: format!("Site {id}"),
                tx_power_dbm: Some(17.0),
                ..Default::default()
            });
        }
        mesh.add_link(DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 100.0,
            snr_db: 10.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        let snapshot = mesh.analysis_source_snapshot();
        assert!(std::ptr::eq(
            mesh.get_node(1).unwrap(),
            snapshot.get_node(1).unwrap()
        ));
        let task = defer_gis_export_data(snapshot, coverage(), Vec::new(), [1].into());
        let (release, held) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            held.recv().unwrap();
            task()
        });
        assert_eq!(
            Arc::strong_count(&mesh.systems),
            2,
            "capture must retain shared graph inputs until worker materialization"
        );
        mesh.frequency_mhz = 433.0;
        let mut edited = mesh.get_node(1).unwrap().clone();
        edited.name = "Changed after capture".into();
        mesh.update_node(1, edited);
        release.send(()).unwrap();
        let exported = worker.join().unwrap();
        assert_eq!(
            exported
                .nodes
                .iter()
                .find(|node| node.id == 1)
                .unwrap()
                .name,
            "Site 1"
        );
        assert_eq!(exported.links.len(), 1);
        assert_eq!(exported.links[0].target_id, 2);
        assert_eq!(exported.node_rf[&1].tx_power_dbm, 17.0);
        assert_eq!(exported.frequency_mhz, 915.0);
        assert_eq!(exported.selected_node_ids, [1].into());
        assert_eq!(Arc::strong_count(&mesh.systems), 1);
    }
}
