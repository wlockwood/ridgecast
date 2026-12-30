use super::*;

impl RidgeCastApp {
    /// Applies `change` to every node in `ids` and records the whole batch as a
    /// single undo entry. Nodes the change leaves untouched are skipped, so
    /// enabling an already-enabled node costs nothing.
    ///
    /// A batch of one still lands as a plain [`NetworkCommand::NodeEdited`] so
    /// the cheaper single-node recalculation path stays available.
    /// Returns the ids that actually changed.
    pub(super) fn edit_nodes_in_batch(
        &mut self,
        ids: &[crate::graph::models::NodeId],
        mut change: impl FnMut(&mut NodeProfile),
    ) -> Vec<crate::graph::models::NodeId> {
        let mut pairs: Vec<(NodeProfile, NodeProfile)> = Vec::new();
        for id in ids {
            let Some(before) = self.mesh.get_node(*id).cloned() else {
                continue;
            };
            let mut after = before.clone();
            change(&mut after);
            if after != before {
                pairs.push((before, after));
            }
        }
        if pairs.is_empty() {
            return Vec::new();
        }

        for (_, after) in &pairs {
            self.mesh.update_node(after.id, after.clone());
        }
        let changed: Vec<crate::graph::models::NodeId> =
            pairs.iter().map(|(_, after)| after.id).collect();
        if pairs.len() == 1 {
            let (before, after) = pairs.remove(0);
            self.push_command(NetworkCommand::NodeEdited { before, after });
        } else {
            self.push_command(NetworkCommand::MultipleNodesEdited(pairs));
        }
        self.save_network();
        changed
    }

    /// Clears the per-node coverage range on a batch of nodes as one undoable
    /// command, sending them back to the network-wide default.
    pub(crate) fn reset_node_coverage_ranges(&mut self, ids: &[crate::graph::models::NodeId]) {
        let mut previous_ranges = Vec::new();
        for &id in ids {
            if let Some(mut node) = self.mesh.get_node(id).cloned()
                && let Some(range) = node.coverage_range_m.take()
            {
                previous_ranges.push((id, range));
                self.mesh.update_node(id, node);
            }
        }
        if !previous_ranges.is_empty() {
            self.push_command(NetworkCommand::NodeCoverageRangesReset(previous_ranges));
            self.save_network();
        }
    }

    /// Shows or hides a batch of nodes as one undoable command. Visibility does
    /// not affect link math, so nothing is recalculated.
    pub(crate) fn set_nodes_hidden(&mut self, ids: &[crate::graph::models::NodeId], hidden: bool) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        self.edit_nodes_in_batch(ids, |node| node.hidden = hidden);
    }

    /// Enables or disables a batch of nodes as one undoable command, then
    /// recalculates the links the change affects.
    pub(crate) fn set_nodes_enabled(
        &mut self,
        ctx: &egui::Context,
        ids: &[crate::graph::models::NodeId],
        enabled: bool,
    ) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        let changed = self.edit_nodes_in_batch(ids, |node| node.enabled = enabled);
        match changed.as_slice() {
            [] => return,
            [only] => self.trigger_recalculation(ctx, Some(*only)),
            _ => self.trigger_recalculation(ctx, None),
        }
        self.trigger_coverage_for_selection(ctx, false);
    }

    /// Convert radios to markers, or markers to the requested radio role.
    pub(crate) fn convert_nodes(
        &mut self,
        ctx: &egui::Context,
        ids: &[crate::graph::models::NodeId],
        role: crate::graph::models::NodeType,
    ) {
        use crate::graph::models::NodeType;
        if !self.can_edit_shared_nodes() {
            return;
        }
        self.flush_open_node_edit();
        let changed = self.edit_nodes_in_batch(ids, |node| {
            if (node.node_type == NodeType::Marker) != (role == NodeType::Marker) {
                node.node_type = role.clone();
                if role == NodeType::Marker {
                    node.radio.site = None;
                }
            }
        });
        self.resync_node_edit_baseline();
        match changed.as_slice() {
            [] => return,
            [only] => self.trigger_recalculation(ctx, Some(*only)),
            _ => self.trigger_recalculation(ctx, None),
        }
        self.trigger_coverage_for_selection(ctx, false);
    }

    /// Records `cmd` as the newest undo entry.
    ///
    /// Every mutation that belongs in the history goes through here, so the redo
    /// stack can never be left holding a future that the new command has already
    /// invalidated, and so the history cannot grow without bound: the commands
    /// that carry snapshots (a bulk delete, an import) are large enough that an
    /// unbounded stack is a real memory cost in a long session.
    pub(crate) fn push_command(&mut self, cmd: NetworkCommand) {
        self.invalidate_node_health();
        self.network_document.changed();
        self.history.undo_stack.push(cmd);
        if self.history.undo_stack.len() > MAX_UNDO_DEPTH {
            self.history.undo_stack.remove(0);
        }
        self.history.redo_stack.clear();
        // Anything recorded while an editor that writes straight through is
        // open has already reached the mesh, so its baseline has to move with
        // the command. Otherwise a drag or a context-menu change made with the
        // window open would be recorded a second time when the session ends.
        self.resync_node_edit_baseline();
        self.resync_systems_edit_baseline();
        self.resync_groups_edit_baseline();
    }

    /// Renumbers the network's node ids sequentially, freeing key space once a
    /// long-lived file has burned through it.
    ///
    /// Every id in the network changes, so nothing that stores one survives:
    /// the undo history above all, whose commands would otherwise restore nodes
    /// under ids that now belong to different nodes.
    pub(crate) fn compact_node_ids(&mut self) {
        if self.is_online_network() {
            return;
        }
        self.mesh.compact_node_ids();
        self.reset_history();
        self.selection.selected_nodes.clear();
        self.selection.prev_selected_nodes.clear();
        self.node_edit.editing_node = None;
        self.node_edit.bulk_editing_nodes = None;
        self.dragging_node = None;
        self.link_inspection.evaluate_link = None;
        self.link_inspection.selected_link = None;
        self.link_inspection.selected_link_eval = None;
        self.link_inspection.selected_link_details = None;
        self.link_inspection.hovered_link = None;
        self.neighbor_filter = None;
        self.invalidate_node_health();
        // Node IDs were renumbered, so a pinned pair no longer names the same nodes.
        self.graph_display.independent_paths.unpin();
        self.clear_node_site_scores();
        self.save_network();
    }

    /// Drops the history along with the baselines the write-through editors are
    /// measured against.
    ///
    /// Used by the gestures that replace the whole network -- opening a file,
    /// starting a source import, starting a new network. Each warns first and
    /// leaves no earlier state to step back into, and a baseline left over from
    /// the previous network would otherwise invent an edit against the new one.
    pub(crate) fn reset_history(&mut self) {
        self.history.undo_stack.clear();
        self.history.redo_stack.clear();
        self.node_edit.node_edit_baseline = None;
        self.node_edit.node_attribute_edit = None;
        self.node_edit.bulk_editing_nodes = None;
        self.compaction_warning_dismissed = false;
        self.clipboard_tasks.cancel_add_node_paste();
        self.bulk_add.submit = None;
        self.node_edit.systems_edit_baseline = None;
        self.groups.groups_edit_baseline = None;
        self.coverage_settings.edit_baseline = None;
        self.clear_import_reports();
        self.groups.node_group_filter = crate::app::NodeGroupFilter::All;
        self.groups.node_group_editor = Default::default();
        self.node_edit.node_editor_new_group_draft.clear();
        self.bulk_add.group_target.clear();
        self.imports.file_import_group_target.clear();
        self.imports.online_import_group_target.clear();
    }

    pub(crate) fn allocate_node_id_for_edit(&mut self) -> Option<crate::graph::models::NodeId> {
        if !self.can_edit_shared_nodes() {
            return None;
        }
        match self.mesh.try_generate_node_id() {
            Ok(id) => Some(id),
            Err(error) => {
                self.compaction_warning_dismissed = false;
                self.error_dialog = Some(error);
                None
            }
        }
    }

    fn clear_import_reports(&mut self) {
        self.imports.node_import_report = None;
        self.imports.network_merge_report = None;
        self.imports.rm_import_collisions = None;
        self.imports.rm_import_no_changes = None;
        self.imports.show_rm_warnings = None;
    }

    /// Moves `cmd` one step in `direction` and reports what has to be re-solved.
    ///
    /// Undo and redo differ only in which side of each command they write, so
    /// they share this and cannot drift apart as commands are added.
    fn apply_network_command(
        &mut self,
        ctx: &egui::Context,
        cmd: &NetworkCommand,
        direction: CommandDirection,
    ) -> RecalcScope {
        let forward = direction == CommandDirection::Redo;
        match cmd {
            NetworkCommand::AlternativesChanged { before, after } => {
                self.mesh.config.alternatives = if forward { after } else { before }.clone();
                RecalcScope::None
            }
            NetworkCommand::Compound(commands) => {
                let mut scope = RecalcScope::None;
                if forward {
                    for command in commands {
                        scope = combined_scope(
                            scope,
                            self.apply_network_command(ctx, command, direction),
                        );
                    }
                } else {
                    // Undo walks a compound backwards so later steps are reversed first.
                    for command in commands.iter().rev() {
                        scope = combined_scope(
                            scope,
                            self.apply_network_command(ctx, command, direction),
                        );
                    }
                }
                scope
            }
            NetworkCommand::NodeAdded(node) => {
                if forward {
                    self.mesh.add_node(node.clone());
                } else {
                    self.mesh.remove_node(node.id);
                }
                RecalcScope::Node(node.id)
            }
            NetworkCommand::MultipleNodesAdded(nodes) => {
                if forward {
                    for node in nodes {
                        self.mesh.add_node(node.clone());
                    }
                } else {
                    for node in nodes {
                        self.mesh.remove_node(node.id);
                    }
                }
                RecalcScope::All
            }
            NetworkCommand::NodeRemoved { node, links } => {
                if forward {
                    self.mesh.remove_node(node.id);
                } else {
                    self.mesh.add_node(node.clone());
                    for link in links {
                        self.mesh.add_link(link.clone());
                    }
                }
                RecalcScope::Node(node.id)
            }
            NetworkCommand::NodeEdited { before, after } => {
                let target = if forward { after } else { before };
                self.mesh.update_node(target.id, target.clone());
                node_edit_recalc_scope(before, after)
            }
            NetworkCommand::NodeMoved {
                id,
                before_lat,
                before_lon,
                after_lat,
                after_lon,
            } => {
                let Some(mut node) = self.mesh.get_node(*id).cloned() else {
                    return RecalcScope::None;
                };
                node.lat = if forward { *after_lat } else { *before_lat };
                node.lon = if forward { *after_lon } else { *before_lon };
                self.mesh.update_node(*id, node);
                RecalcScope::Node(*id)
            }
            NetworkCommand::MultipleNodesRemoved(removed_items) => {
                if forward {
                    remove_nodes_again(&mut self.mesh, removed_items);
                } else {
                    restore_removed_nodes(&mut self.mesh, removed_items);
                }
                RecalcScope::All
            }
            NetworkCommand::MultipleNodesEdited(pairs) => {
                apply_edited_nodes(&mut self.mesh, pairs, forward);
                pairs
                    .iter()
                    .fold(RecalcScope::None, |scope, (before, after)| {
                        combined_scope(scope, node_edit_recalc_scope(before, after))
                    })
            }
            NetworkCommand::MultipleNodesImported(entries) => {
                apply_imported_nodes(&mut self.mesh, entries, forward);
                RecalcScope::All
            }
            NetworkCommand::SystemsChanged { before, after } => {
                let target = if forward { after } else { before };
                self.mesh.systems = target.clone();
                RecalcScope::All
            }
            NetworkCommand::GroupsChanged { before, after } => {
                let target = if forward { after } else { before };
                self.mesh.set_groups(target.clone());
                RecalcScope::None
            }
            NetworkCommand::SettingsChanged { before, after } => {
                let target = if forward { after } else { before };
                if before.frequency_mhz == after.frequency_mhz {
                    self.mesh.config = target.config.clone();
                } else {
                    target.restore(&mut self.mesh);
                }
                self.coverage_settings.hex_resolution_m =
                    self.mesh.config.coverage_hex_resolution_m;
                self.coverage_settings.range_m = self.mesh.config.coverage_range_m;
                RecalcScope::All
            }
            NetworkCommand::NetworkReplaced { before, after } => {
                let target = if forward { after } else { before };
                self.mesh = (**target).clone();
                self.vectors.overlays = self.mesh.config.vector_overlays.clone();
                self.restore_coverage_workspace();
                self.coverage_settings.hex_resolution_m =
                    self.mesh.config.coverage_hex_resolution_m;
                self.coverage_settings.range_m = self.mesh.config.coverage_range_m;
                RecalcScope::All
            }
            NetworkCommand::CoverageWorkspaceChanged { before, after } => {
                let target = if forward { after } else { before };
                let rf_changed = !self
                    .coverage_workspace()
                    .same_calculation(&target.workspace)
                    || self.coverage_settings.hex_resolution_m != target.resolution_m
                    || self.coverage_settings.range_m != target.range_m;
                self.coverage_settings.hex_resolution_m = target.resolution_m;
                self.coverage_settings.range_m = target.range_m;
                self.mesh.config.coverage_hex_resolution_m = target.resolution_m;
                self.mesh.config.coverage_range_m = target.range_m;
                self.mesh.config.coverage_workspace = Some(target.workspace.clone());
                self.restore_coverage_workspace();
                self.coverage_settings.edit_baseline = None;
                if rf_changed {
                    RecalcScope::Coverage
                } else {
                    self.selection.prev_selected_nodes = self.selection.selected_nodes.clone();
                    self.trigger_visual_processing(ctx);
                    self.coverage_display.mesh_cache.invalidate();
                    self.coverage_display
                        .previous_coverage_mesh_cache
                        .invalidate();
                    RecalcScope::None
                }
            }
            NetworkCommand::NodeCoverageRangesReset(previous_ranges) => {
                for &(id, range) in previous_ranges {
                    if let Some(mut node) = self.mesh.get_node(id).cloned() {
                        node.coverage_range_m = (!forward).then_some(range);
                        self.mesh.update_node(id, node);
                    }
                }
                RecalcScope::Coverage
            }
            NetworkCommand::VectorLayersChanged { before, after } => {
                self.vectors.overlays = if forward {
                    after.clone()
                } else {
                    before.clone()
                };
                self.mesh.config.vector_overlays = self.vectors.overlays.clone();
                RecalcScope::None
            }
        }
    }

    /// Shared tail of undo and redo: persist the network and re-solve whatever
    /// the command touched, after dropping any UI state that pointed at a node
    /// the step has taken away.
    fn finish_network_command(&mut self, ctx: &egui::Context, scope: RecalcScope) {
        self.clear_import_reports();
        self.forget_missing_nodes();
        self.node_edit.node_attribute_edit = None;
        self.resync_node_edit_baseline();
        self.resync_systems_edit_baseline();
        self.resync_groups_edit_baseline();
        self.save_network();

        match scope {
            RecalcScope::None => {}
            RecalcScope::Coverage => {
                self.trigger_coverage_for_selection(ctx, false);
            }
            RecalcScope::Node(id) => {
                self.trigger_coverage_for_selection(ctx, false);
                self.trigger_recalculation(ctx, Some(id));
            }
            RecalcScope::All => {
                self.trigger_recalculation(ctx, None);
                self.trigger_coverage_for_selection(ctx, false);
            }
        }
    }

    /// Undoes the last network command, restoring the previous state.
    pub fn undo(&mut self, ctx: &egui::Context) {
        if self.online_history_blocker().is_some() {
            return;
        }
        // The editors that write straight through to the mesh have changes the
        // history has not seen yet. Bank those first, so Ctrl+Z undoes what the
        // user just typed rather than the edit before it.
        self.flush_open_node_edit();
        self.commit_systems_edit();
        self.commit_groups_edit();
        self.flush_coverage_edit();
        if self
            .network_history_blocker(self.history.undo_stack.last())
            .is_some()
        {
            return;
        }
        let Some(cmd) = self.history.undo_stack.pop() else {
            return;
        };
        let scope = self.apply_network_command(ctx, &cmd, CommandDirection::Undo);
        self.history.redo_stack.push(cmd);
        self.finish_network_command(ctx, scope);
    }

    /// Redoes the last undone network command, reapplying the change.
    pub(crate) fn redo(&mut self, ctx: &egui::Context) {
        if self.online_history_blocker().is_some() {
            return;
        }
        self.flush_open_node_edit();
        self.commit_systems_edit();
        self.commit_groups_edit();
        self.flush_coverage_edit();
        if self
            .network_history_blocker(self.history.redo_stack.last())
            .is_some()
        {
            return;
        }
        let Some(cmd) = self.history.redo_stack.pop() else {
            return;
        };
        let scope = self.apply_network_command(ctx, &cmd, CommandDirection::Redo);
        self.network_document.changed();
        self.history.undo_stack.push(cmd);
        self.finish_network_command(ctx, scope);
    }

    pub(crate) fn network_history_blocker(
        &self,
        command: Option<&NetworkCommand>,
    ) -> Option<&'static str> {
        self.online_history_blocker().or_else(|| {
            if !self.is_online_network() {
                return None;
            }
            match history_permission(command?) {
                HistoryPermission::Nodes if !self.can_edit_shared_nodes() => {
                    Some("This link allows undoing or redoing local workspace changes only.")
                }
                HistoryPermission::Catalog if !self.can_edit_shared_catalog() => {
                    Some("Open the shared network as its administrator or publisher to change shared radio settings or groups.")
                }
                HistoryPermission::LocalProject => {
                    Some("This change can be undone or redone in a local project.")
                }
                _ => None,
            }
        })
    }

    /// Records what the single-node editor has written through so far as its own
    /// undo entry, leaving the window open and starting a fresh entry from here.
    pub(crate) fn flush_open_node_edit(&mut self) {
        let Some((id, before)) = self.node_edit.node_edit_baseline.take() else {
            return;
        };
        let Some(after) = self.mesh.get_node(id).cloned() else {
            return;
        };
        if after != before {
            self.push_command(NetworkCommand::NodeEdited {
                before,
                after: after.clone(),
            });
        }
        if self.node_edit.editing_node.is_some() {
            self.node_edit.node_edit_baseline = Some((id, after));
        }
    }

    /// Re-reads the open editor's baseline from the mesh, so an undo or redo
    /// that moved the node under the editor does not leave the next entry
    /// measured against a state that is no longer on screen.
    pub(crate) fn resync_node_edit_baseline(&mut self) {
        self.node_edit.node_edit_baseline = self
            .node_edit
            .editing_node
            .as_ref()
            .map(|(id, ..)| *id)
            .and_then(|id| self.mesh.get_node(id).map(|node| (id, node.clone())));
    }

    /// Re-reads the open Systems Manager's baseline from the mesh, for the same
    /// reason as [`Self::resync_node_edit_baseline`].
    fn resync_systems_edit_baseline(&mut self) {
        if self.node_edit.systems_edit_baseline.is_some() {
            self.node_edit.systems_edit_baseline = Some(self.mesh.systems.clone());
        }
    }

    /// Records everything the Systems Manager has changed since it last settled
    /// as a single undo entry, and reports whether there was anything to record.
    ///
    /// Adding, duplicating, deleting and editing a system are all described by
    /// the table on either side of the change, so they share one command.
    pub(crate) fn commit_systems_edit(&mut self) -> bool {
        let Some(baseline) = self.node_edit.systems_edit_baseline.as_ref() else {
            return false;
        };
        // Compared before cloning: this runs on every frame the window is open,
        // and the common answer is that nothing has moved.
        if std::sync::Arc::ptr_eq(baseline, &self.mesh.systems)
            || baseline.as_ref() == self.mesh.systems.as_ref()
        {
            return false;
        }
        let before = baseline.clone();
        let after = self.mesh.systems.clone();
        self.push_command(NetworkCommand::SystemsChanged { before, after });
        true
    }

    fn resync_groups_edit_baseline(&mut self) {
        if self.groups.groups_edit_baseline.is_some() {
            self.groups.groups_edit_baseline = Some(self.mesh.groups.clone());
        }
    }

    /// Records everything the Node Groups Manager changed since it last settled as one undo entry.
    pub(crate) fn commit_groups_edit(&mut self) -> bool {
        let Some(baseline) = self.groups.groups_edit_baseline.as_ref() else {
            return false;
        };
        if std::sync::Arc::ptr_eq(baseline, &self.mesh.groups)
            || baseline.as_ref() == self.mesh.groups.as_ref()
        {
            return false;
        }
        let before = baseline.clone();
        let after = self.mesh.groups.clone();
        self.push_command(NetworkCommand::GroupsChanged { before, after });
        true
    }

    /// Creates or resolves a node group with `name` and optional `color`, recording an undo step.
    pub(crate) fn create_node_group(
        &mut self,
        name: &str,
        color: Option<[u8; 4]>,
        members: &[crate::graph::models::NodeId],
    ) -> Option<String> {
        if !self.can_edit_shared_catalog() {
            return None;
        }
        self.flush_open_node_edit();
        self.commit_groups_edit();
        let before = self.mesh.groups.clone();
        let id = self.mesh.ensure_group_by_display_name(name, color)?;
        self.record_group_assignment(before, members, std::slice::from_ref(&id));
        Some(id)
    }

    /// Deletes a node group and removes its ID from all member nodes in a single undoable step.
    pub(crate) fn delete_node_group(&mut self, group_id: &str) {
        if !self.can_edit_shared_catalog() {
            return;
        }
        self.commit_groups_edit();
        let before_groups = self.mesh.groups.clone();
        if self.mesh.remove_group(group_id).is_none() {
            return;
        }
        let member_ids = self.mesh.group_member_ids(group_id);
        let mut pairs: Vec<(NodeProfile, NodeProfile)> = Vec::new();
        for id in member_ids {
            let Some(before) = self.mesh.get_node(id).cloned() else {
                continue;
            };
            let mut after = before.clone();
            if after.remove_group(group_id) {
                self.mesh.update_node(id, after.clone());
                pairs.push((before, after));
            }
        }
        let groups_cmd = NetworkCommand::GroupsChanged {
            before: before_groups,
            after: self.mesh.groups.clone(),
        };
        if pairs.is_empty() {
            self.push_command(groups_cmd);
        } else {
            let nodes_cmd = if pairs.len() == 1 {
                let (before, after) = pairs.remove(0);
                NetworkCommand::NodeEdited { before, after }
            } else {
                NetworkCommand::MultipleNodesEdited(pairs)
            };
            self.push_command(NetworkCommand::Compound(vec![groups_cmd, nodes_cmd]));
        }
        if self.groups.node_group_filter == crate::app::NodeGroupFilter::Group(group_id.to_string())
        {
            self.groups.node_group_filter = crate::app::NodeGroupFilter::All;
        }
        self.save_network();
    }

    /// Adds all nodes in `ids` to all groups in `group_ids` as one undoable edit.
    pub(crate) fn add_nodes_to_groups(
        &mut self,
        ids: &[crate::graph::models::NodeId],
        group_ids: &[String],
    ) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        self.edit_nodes_in_batch(ids, |node| {
            for gid in group_ids {
                node.add_group(gid.clone());
            }
        });
    }

    /// Removes all nodes in `ids` from all groups in `group_ids` as one undoable edit.
    pub(crate) fn remove_nodes_from_groups(
        &mut self,
        ids: &[crate::graph::models::NodeId],
        group_ids: &[String],
    ) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        self.edit_nodes_in_batch(ids, |node| {
            for gid in group_ids {
                node.remove_group(gid);
            }
        });
    }

    /// Removes all nodes in `ids` from every group as one undoable edit.
    pub(crate) fn clear_nodes_groups(&mut self, ids: &[crate::graph::models::NodeId]) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        self.edit_nodes_in_batch(ids, |node| {
            node.groups.clear();
        });
    }

    /// Toggles membership of `ids` in `group_id`: removes if all are members, otherwise adds all.
    pub(crate) fn toggle_nodes_in_group(
        &mut self,
        ids: &[crate::graph::models::NodeId],
        group_id: &str,
    ) {
        let existing_nodes: Vec<&NodeProfile> = ids
            .iter()
            .filter_map(|id| self.mesh.get_node(*id))
            .collect();
        if existing_nodes.is_empty() {
            return;
        }
        let all_in_group = existing_nodes.iter().all(|node| node.in_group(group_id));
        let group = vec![group_id.to_string()];
        if all_in_group {
            self.remove_nodes_from_groups(ids, &group);
        } else {
            self.add_nodes_to_groups(ids, &group);
        }
    }

    /// Resolves `target` (creating any named groups) and adds all `ids` to those groups undoably.
    pub(crate) fn apply_import_group_target_to_nodes(
        &mut self,
        ids: &[crate::graph::models::NodeId],
        target: &crate::graph::models::ImportGroupTarget,
    ) -> Vec<String> {
        if target.is_empty() || !ids.iter().any(|id| self.mesh.get_node(*id).is_some()) {
            return Vec::new();
        }
        self.flush_open_node_edit();
        self.commit_groups_edit();
        let before_groups = self.mesh.groups.clone();
        let resolved_ids = self.mesh.resolve_import_group_target(target);
        if resolved_ids.is_empty() {
            return Vec::new();
        }
        self.record_group_assignment(before_groups, ids, &resolved_ids);
        resolved_ids
    }

    fn record_group_assignment(
        &mut self,
        before_groups: Arc<std::collections::HashMap<String, crate::graph::models::NodeGroup>>,
        ids: &[crate::graph::models::NodeId],
        resolved_ids: &[String],
    ) {
        if self.is_online_network() {
            return;
        }
        let groups_changed = self.mesh.groups != before_groups;
        let mut pairs: Vec<(NodeProfile, NodeProfile)> = Vec::new();
        for id in ids {
            let Some(before) = self.mesh.get_node(*id).cloned() else {
                continue;
            };
            let mut after = before.clone();
            for gid in resolved_ids {
                after.add_group(gid.as_str());
            }
            if after != before {
                self.mesh.update_node(*id, after.clone());
                pairs.push((before, after));
            }
        }
        let mut cmds: Vec<NetworkCommand> = Vec::new();
        if groups_changed {
            cmds.push(NetworkCommand::GroupsChanged {
                before: before_groups,
                after: self.mesh.groups.clone(),
            });
            self.groups.new_group_color_draft = self.mesh.next_default_group_color();
        }
        if pairs.len() == 1 {
            let (before, after) = pairs.remove(0);
            cmds.push(NetworkCommand::NodeEdited { before, after });
        } else if !pairs.is_empty() {
            cmds.push(NetworkCommand::MultipleNodesEdited(pairs));
        }
        if cmds.len() == 1 {
            self.push_command(cmds.pop().expect("one group command"));
            self.save_network();
        } else if !cmds.is_empty() {
            self.push_command(NetworkCommand::Compound(cmds));
            self.save_network();
        }
    }

    /// Drops UI state that names a node the mesh no longer has. Undo and redo
    /// both add and remove nodes, and a selection, editor or link overlay left
    /// pointing at a vanished node keeps drawing and answering clicks.
    pub(crate) fn forget_missing_nodes(&mut self) {
        let present = |id: &crate::graph::models::NodeId| self.mesh.get_node(*id).is_some();

        let editing_gone = self
            .node_edit
            .editing_node
            .as_ref()
            .is_some_and(|(id, ..)| !present(id));
        let dragging_gone = self
            .dragging_node
            .as_ref()
            .is_some_and(|dragging| !present(&dragging.id));
        let evaluate_gone = self
            .link_inspection
            .evaluate_link
            .as_ref()
            .is_some_and(|(source, target, _)| !present(source) || !present(target));
        let selected_link_gone = self
            .link_inspection
            .selected_link
            .as_ref()
            .is_some_and(|(source, target)| !present(source) || !present(target));
        let hovered_link_gone = self
            .link_inspection
            .hovered_link
            .as_ref()
            .is_some_and(|(source, target)| !present(source) || !present(target));
        let missing_selection: Vec<crate::graph::models::NodeId> = self
            .selection
            .selected_nodes
            .iter()
            .copied()
            .filter(|id| !present(id))
            .collect();

        for id in missing_selection {
            self.selection.selected_nodes.remove(&id);
        }
        if editing_gone {
            self.node_edit.editing_node = None;
        }
        if dragging_gone {
            self.dragging_node = None;
        }
        if evaluate_gone {
            self.link_inspection.evaluate_link = None;
        }
        if selected_link_gone {
            self.link_inspection.selected_link = None;
            self.link_inspection.selected_link_eval = None;
            self.link_inspection.selected_link_details = None;
        }
        if hovered_link_gone {
            self.link_inspection.hovered_link = None;
        }
    }
}
