use super::*;

impl RidgeCastApp {
    /// Selects every node the map shows (the same set as Ctrl+A).
    pub fn select_all_nodes(&mut self) {
        self.selection.selected_nodes =
            crate::app::menu_commands::visible_node_selection(&self.mesh, None);
    }

    /// Selects the shown nodes inside the current map viewport; no-op before bounds are known.
    pub fn select_nodes_in_view(&mut self, ctx: &egui::Context) {
        if self.map_3d.active() {
            self.select_scene_nodes_in_view(ctx);
            return;
        }
        if let Some(bounds) = self.visible_bounds {
            self.selection.selected_nodes =
                crate::app::menu_commands::visible_node_selection(&self.mesh, Some(bounds));
        }
    }

    /// The ground "Show on map" should frame for one download.
    ///
    /// A download requested for its own sake is its own extent. The ones a
    /// propagation run triggers are not: a 3 m link corridor and a clutter blob
    /// are both far too small to recognize on their own, so a corridor is framed
    /// on the two nodes it joins and a node on every link it has. A node with no
    /// links, or one that has since been deleted, falls back to the extent.
    pub(crate) fn download_focus_bounds(
        &self,
        download: &crate::engine::download_tracker::ActiveDownload,
    ) -> crate::engine::terrain::RasterBounds {
        use crate::engine::download_tracker::DownloadContext;
        let framed = match &download.request_context {
            Some(DownloadContext::LinkCorridor { a, b, .. }) => self.bounds_over_nodes(&[*a, *b]),
            Some(DownloadContext::NodeCoverage { node, .. })
            | Some(DownloadContext::ProximityBlob { node, .. }) => {
                let (incoming, outgoing) = self.mesh.get_node_links(*node);
                let mut ids = vec![*node];
                ids.extend(
                    incoming
                        .iter()
                        .map(|link| link.source_id)
                        .chain(outgoing.iter().map(|link| link.target_id)),
                );
                self.bounds_over_nodes(&ids)
            }
            None => None,
        };
        framed.unwrap_or(download.bounds)
    }

    /// The extent containing every one of these nodes that still exists, or
    /// `None` when none of them do.
    fn bounds_over_nodes(
        &self,
        ids: &[crate::graph::models::NodeId],
    ) -> Option<crate::engine::terrain::RasterBounds> {
        let mut bounds: Option<crate::engine::terrain::RasterBounds> = None;
        for node in ids.iter().filter_map(|id| self.mesh.get_node(*id)) {
            let extent = bounds.get_or_insert(crate::engine::terrain::RasterBounds {
                west: node.lon,
                east: node.lon,
                south: node.lat,
                north: node.lat,
            });
            extent.west = extent.west.min(node.lon);
            extent.east = extent.east.max(node.lon);
            extent.south = extent.south.min(node.lat);
            extent.north = extent.north.max(node.lat);
        }
        bounds
    }

    /// Computes the bounding coordinates `(min_lon, max_lon, min_lat, max_lat)`
    /// encompassing all active nodes (`enabled && !hidden`) in a mesh network.
    ///
    /// If no active nodes exist, falls back to framing all nodes in the network.
    /// Returns `None` if the network contains no nodes.
    pub(crate) fn active_mesh_bounds(mesh: &MeshNetwork) -> Option<(f64, f64, f64, f64)> {
        let mut min_lon = f64::MAX;
        let mut max_lon = f64::MIN;
        let mut min_lat = f64::MAX;
        let mut max_lat = f64::MIN;
        let mut count = 0;

        for node in mesh.nodes().filter(|n| n.enabled && !n.hidden) {
            min_lon = min_lon.min(node.lon);
            max_lon = max_lon.max(node.lon);
            min_lat = min_lat.min(node.lat);
            max_lat = max_lat.max(node.lat);
            count += 1;
        }

        if count == 0 {
            for node in mesh.nodes() {
                min_lon = min_lon.min(node.lon);
                max_lon = max_lon.max(node.lon);
                min_lat = min_lat.min(node.lat);
                max_lat = max_lat.max(node.lat);
                count += 1;
            }
        }

        if count > 0 {
            Some((min_lon, max_lon, min_lat, max_lat))
        } else {
            None
        }
    }

    /// Calculates the Web Mercator center position `(center_lon, center_lat)` and zoom level
    /// that fits a geographic bounding box within a given pixel viewport width and height.
    ///
    /// Returns `(center_lon, center_lat, zoom)`. Zoom assumes 256 px tiles and is clamped to
    /// 2..=15; boxes narrower than about 0.005 degrees are treated as that size so a single
    /// node does not zoom to infinity, and 20% of the viewport is kept as margin.
    pub(crate) fn calculate_fit_viewport(
        min_lon: f64,
        max_lon: f64,
        min_lat: f64,
        max_lat: f64,
        viewport_width: f64,
        viewport_height: f64,
    ) -> (f64, f64, f64) {
        let center_lon = (min_lon + max_lon) / 2.0;

        let lat_to_mercator_y = |lat_deg: f64| -> f64 {
            // Web Mercator is undefined at the poles; this is its standard latitude limit.
            let clamped_lat = lat_deg.clamp(-85.05112878, 85.05112878);
            let lat_rad = clamped_lat.to_radians();
            0.5 - ((lat_rad.tan() + (1.0 / lat_rad.cos())).ln() / (2.0 * std::f64::consts::PI))
        };

        let y_min = lat_to_mercator_y(max_lat);
        let y_max = lat_to_mercator_y(min_lat);

        let y_center = (y_min + y_max) / 2.0;
        let center_lat = ((std::f64::consts::PI * (1.0 - 2.0 * y_center))
            .sinh()
            .atan())
        .to_degrees();

        let dlon = (max_lon - min_lon).max(0.005);
        let dy = (y_max - y_min).abs().max(0.005 / 360.0);

        let usable_width = viewport_width.max(100.0) * 0.8;
        let usable_height = viewport_height.max(100.0) * 0.8;

        let zoom_lon = ((usable_width * 360.0) / (256.0 * dlon)).log2();
        let zoom_lat = (usable_height / (256.0 * dy)).log2();

        let zoom = zoom_lon.min(zoom_lat).clamp(2.0, 15.0);
        (center_lon, center_lat, zoom)
    }

    /// Returns the bounding coordinates `(min_lon, max_lon, min_lat, max_lat)`
    /// encompassing all active nodes (`enabled && !hidden`).
    ///
    /// If no active nodes exist, falls back to framing all nodes in the network.
    /// Returns `None` if the network contains no nodes.
    pub(crate) fn active_nodes_bounds(&self) -> Option<(f64, f64, f64, f64)> {
        Self::active_mesh_bounds(&self.mesh)
    }

    /// Pan and zoom the map so that all active network nodes (or all nodes if
    /// none are active) fit comfortably in the viewport.
    pub(crate) fn fit_to_active_nodes(&mut self) {
        if let Some((min_lon, max_lon, min_lat, max_lat)) = self.active_nodes_bounds() {
            self.fit_bounds(min_lon, max_lon, min_lat, max_lat);
        }
    }

    /// Returns the nodes a coverage calculation covers, for framing and range display.
    ///
    /// Mirrors `trigger_coverage_for_selection`, except that an empty selection means every
    /// enabled, visible node, and if that is empty too, every node in the network.
    pub(crate) fn evaluated_coverage_nodes(&self) -> Vec<ResolvedNodeProfile> {
        let mut nodes = Vec::new();
        if self.effective_coverage_merge_mode() == CoverageMergeMode::UniqueCoverage
            && self.selection.selected_nodes.len() == 1
        {
            for node in self.mesh.nodes() {
                if node.enabled
                    && !node.hidden
                    && node.node_type != crate::graph::models::NodeType::Marker
                    && let Some(resolved) = self.mesh.resolve_node(node.id)
                {
                    nodes.push(resolved);
                }
            }
        } else if !self.selection.selected_nodes.is_empty() {
            for id in &self.selection.selected_nodes {
                if let Some(node) = self.mesh.get_node(*id)
                    && node.enabled
                    && !node.hidden
                    && node.node_type != crate::graph::models::NodeType::Marker
                    && let Some(resolved) = self.mesh.resolve_node(*id)
                {
                    nodes.push(resolved);
                }
            }
        } else {
            for node in self.mesh.nodes() {
                if node.enabled
                    && !node.hidden
                    && node.node_type != crate::graph::models::NodeType::Marker
                    && let Some(resolved) = self.mesh.resolve_node(node.id)
                {
                    nodes.push(resolved);
                }
            }
        }
        nodes.extend(self.selected_ham_coverage_nodes());
        if nodes.is_empty() {
            for node in self.mesh.nodes() {
                if let Some(resolved) = self.mesh.resolve_node(node.id) {
                    nodes.push(resolved);
                }
            }
        }
        nodes
    }

    /// Computes the geographic bounding box `(min_lon, max_lon, min_lat, max_lat)`
    /// that encloses the evaluation ranges of the provided nodes `(lat, lon, range_m)`.
    ///
    /// A flat-earth approximation (111.32 km per degree of latitude, longitude scaled by
    /// cos(lat), floored at 0.01 near the poles) that is good enough for framing the view. The
    /// result is clipped to +/-180 longitude and +/-85 latitude.
    pub(crate) fn calculate_coverage_evaluation_range_bounds(
        nodes: &[(f64, f64, Option<f64>)],
        default_range_m: f64,
    ) -> Option<(f64, f64, f64, f64)> {
        if nodes.is_empty() {
            return None;
        }

        let lat_to_m = 111320.0;
        let mut min_lat = 90.0_f64;
        let mut max_lat = -90.0_f64;
        let mut min_lon = 180.0_f64;
        let mut max_lon = -180.0_f64;

        for &(lat, lon, node_range) in nodes {
            let range = node_range.unwrap_or(default_range_m).max(0.0);
            let lat_offset = range / lat_to_m;
            let lon_scale = lat.to_radians().cos().abs().max(0.01);
            let lon_offset = range / (lat_to_m * lon_scale);

            min_lat = min_lat.min(lat - lat_offset);
            max_lat = max_lat.max(lat + lat_offset);
            min_lon = min_lon.min(lon - lon_offset);
            max_lon = max_lon.max(lon + lon_offset);
        }

        if min_lon <= max_lon && min_lat <= max_lat {
            Some((
                min_lon.max(-180.0),
                max_lon.min(180.0),
                min_lat.max(-85.0),
                max_lat.min(85.0),
            ))
        } else {
            None
        }
    }

    /// Returns the geographic bounding box enclosing the evaluation range of all evaluated nodes.
    pub(crate) fn coverage_evaluation_range_bounds(&self) -> Option<(f64, f64, f64, f64)> {
        let nodes = self.evaluated_coverage_nodes();
        let items: Vec<(f64, f64, Option<f64>)> = nodes
            .iter()
            .map(|n| (n.lat, n.lon, n.coverage_range_m))
            .collect();
        Self::calculate_coverage_evaluation_range_bounds(&items, self.coverage_settings.range_m)
    }

    /// Pan and zoom the viewport to exactly fit the range of coverage evaluation.
    pub(crate) fn fit_to_coverage_range(&mut self) {
        if let Some((min_lon, max_lon, min_lat, max_lat)) = self.coverage_evaluation_range_bounds()
        {
            self.fit_bounds(min_lon, max_lon, min_lat, max_lat);
        }
    }

    /// Computes the geographic bounding box `(min_lon, max_lon, min_lat, max_lat)`
    /// that encloses all visible hexels according to the fade margin settings.
    ///
    /// Skips cells with no polygon, a fully transparent color, or an SNR below the marginal
    /// threshold (and below the Best Unit threshold in that mode).
    pub(crate) fn calculate_visible_coverage_bounds(
        cells: &[HexCell],
        snr_marginal: f64,
        best_unit_threshold: f64,
        merge_mode: CoverageMergeMode,
    ) -> Option<(f64, f64, f64, f64)> {
        Self::coverage_polygon_bounds(cells.iter().filter(|hex| {
            hex.color_rgba.3 != 0
                && hex.snr_db >= snr_marginal
                && (merge_mode != CoverageMergeMode::BestUnit || hex.snr_db >= best_unit_threshold)
        }))
    }

    /// Bounds ordered west, east, south, north, over the supplied cells' vertices.
    pub(crate) fn coverage_polygon_bounds<'a>(
        cells: impl Iterator<Item = &'a HexCell>,
    ) -> Option<(f64, f64, f64, f64)> {
        let (mut west, mut east) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut south, mut north) = (f64::INFINITY, f64::NEG_INFINITY);
        for &(lat, lon) in cells.flat_map(|hex| &hex.polygon) {
            if lat.is_finite() && lon.is_finite() {
                west = west.min(lon);
                east = east.max(lon);
                south = south.min(lat);
                north = north.max(lat);
            }
        }
        (west <= east && south <= north).then_some((west, east, south, north))
    }

    fn fit_coverage_source(&self) -> (&Arc<Vec<HexCell>>, (f64, f64, CoverageMergeMode)) {
        let (overlay, cells) = self.coverage_map_layer();
        let is_rf = overlay == crate::app::coverage_workspace::ActiveCoverageOverlay::Rf;
        let thresholds = if is_rf {
            (
                self.mesh.config.snr_color_marginal,
                self.mesh.config.best_unit_threshold,
                self.effective_coverage_merge_mode(),
            )
        } else {
            (
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
                CoverageMergeMode::MaxFadeMargin,
            )
        };
        let cells = if is_rf && cells.is_empty() {
            &self.coverage_display.previous_coverage_cache
        } else {
            cells
        };
        (cells, thresholds)
    }

    pub(crate) fn has_evaluation_range(&self) -> bool {
        self.mesh.node_count() > 0
            || (self.effective_show_amateur_overlay() && !self.amateur.selected.is_empty())
    }

    pub(crate) fn fit_overlay_blocker(&self) -> Option<&'static str> {
        if self.fit_coverage_job.is_some() {
            Some("Checking the active overlay bounds…")
        } else if self.coverage_settings.opacity <= 0.0 {
            Some("Increase coverage opacity in Layers to show the overlay.")
        } else if self.map_3d.active() {
            match self.map_3d.coverage.fit_source() {
                Some((cells, _)) if !cells.is_empty() => None,
                _ => Some("Wait for completed RF coverage to appear in 3D."),
            }
        } else if self.coverage_map_layer().1.is_empty() && self.fit_coverage_source().0.is_empty()
        {
            Some("Calculate coverage or show an analysis overlay to fit it.")
        } else {
            None
        }
    }

    /// Scan geometry off-thread and frame it only while its overlay is current.
    pub(crate) fn fit_to_visible_coverage(&mut self, ctx: &egui::Context) {
        if self.fit_overlay_blocker().is_some() {
            return;
        }
        let camera = self.map_3d.active().then(|| self.camera_intent());
        let (cells, thresholds) = if camera.is_some() {
            let Some(source) = self.map_3d.coverage.fit_source() else {
                return;
            };
            source
        } else {
            self.fit_coverage_source()
        };
        let cells = cells.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        self.fit_coverage_job = Some(crate::app::coverage_workspace::FitCoverageJob {
            cells: Arc::downgrade(&cells),
            thresholds,
            receiver,
            camera,
        });
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let bounds = if let Some(camera) = camera {
                crate::app::ui::map_3d::coverage::fit_bounds(&cells, camera.longitude())
            } else {
                Self::calculate_visible_coverage_bounds(
                    &cells,
                    thresholds.0,
                    thresholds.1,
                    thresholds.2,
                )
            };
            let _ = sender.send(bounds);
            ctx.request_repaint();
        });
    }

    pub(super) fn poll_fit_coverage(&mut self) {
        let Some(job) = self.fit_coverage_job.as_ref() else {
            return;
        };
        let result = match job.receiver.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
        };
        let camera = self.map_3d.active().then(|| self.camera_intent());
        let source = if camera.is_some() {
            self.map_3d.coverage.fit_source()
        } else {
            Some(self.fit_coverage_source())
        };
        let matching = job.camera == camera
            && source.is_some_and(|(cells, thresholds)| {
                job.cells.as_ptr() == Arc::as_ptr(cells) && job.thresholds == thresholds
            })
            && self.coverage_settings.opacity > 0.0;
        self.fit_coverage_job = None;
        if matching {
            if let Some((min_lon, max_lon, min_lat, max_lat)) = result {
                self.fit_bounds(min_lon, max_lon, min_lat, max_lat);
            } else {
                self.error_dialog =
                    Some("The active overlay contains no drawable coverage cells.".into());
            }
        }
    }

    /// Centers and zooms the map on the given box. Ignores an inverted box. Falls back to the
    /// last window size, or 800x600, when the map viewport has not been measured yet.
    pub(crate) fn fit_bounds(&mut self, min_lon: f64, max_lon: f64, min_lat: f64, max_lat: f64) {
        if self.defer_3d_fit([min_lon, max_lon, min_lat, max_lat]) {
            return;
        }
        self.fit_flat_bounds(min_lon, max_lon, min_lat, max_lat);
    }

    pub(crate) fn fit_flat_bounds(
        &mut self,
        min_lon: f64,
        max_lon: f64,
        min_lat: f64,
        max_lat: f64,
    ) {
        if min_lon <= max_lon && min_lat <= max_lat {
            let (w, h) = if let Some(size) = self.map_viewport_size {
                (size.x as f64, size.y as f64)
            } else {
                (
                    if self.window.last_window_width > 10.0 {
                        self.window.last_window_width as f64
                    } else {
                        800.0
                    },
                    if self.window.last_window_height > 10.0 {
                        self.window.last_window_height as f64
                    } else {
                        600.0
                    },
                )
            };

            let (center_lon, center_lat, zoom) =
                Self::calculate_fit_viewport(min_lon, max_lon, min_lat, max_lat, w, h);

            self.map_manager.memory.center_at(Position::new(
                crate::app::ui::normalize_lon(center_lon),
                center_lat,
            ));
            let _ = self.map_manager.memory.set_zoom(zoom);
        }
    }
}
