//! The worker builds the review lists and applies accepted pairs. The UI
//! changes the radius by moving a boundary in the sorted suggestions.
use super::{HashMap, NodeId, page};
use crate::analysis::waev::{MAX_MATCH_METRES, MatchStatus, NodeMatch};

pub(super) enum MatchAction {
    Accept(f64),
    Undo,
    Assign(String, NodeId),
    Clear(String),
}

fn eligible_distance(row: &NodeMatch) -> f64 {
    if row.status == MatchStatus::Nearby
        && let Some(candidate) = row.candidates.first()
    {
        candidate.distance_m
    } else {
        f64::INFINITY
    }
}

pub(super) fn accept_pairs(
    mappings: &mut HashMap<String, NodeId>,
    rows: &[NodeMatch],
    radius: f64,
) {
    for row in rows {
        if eligible_distance(row) <= radius
            && let Some(c) = row.candidates.first()
        {
            mappings.insert(row.waev_id.clone(), c.node_id);
        }
    }
}

#[derive(Default)]
pub(super) struct MatchLists {
    suggestions: Vec<usize>,
    matched: Vec<usize>,
    missing: Vec<usize>,
}

impl MatchLists {
    pub(super) fn new(rows: &[NodeMatch]) -> Self {
        let mut lists = Self::default();
        for (i, row) in rows.iter().enumerate() {
            match row.status {
                MatchStatus::Explicit | MatchStatus::Manual => lists.matched.push(i),
                MatchStatus::Unmatched => lists.missing.push(i),
                _ => lists.suggestions.push(i),
            }
        }
        lists
            .suggestions
            .sort_by(|&a, &b| eligible_distance(&rows[a]).total_cmp(&eligible_distance(&rows[b])));
        lists
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Filter {
    All,
    Close,
    Review,
    Matched,
    Missing,
}

pub(super) struct MatchView {
    filter: Filter,
    radius: f64,
}

impl Default for MatchView {
    fn default() -> Self {
        Self {
            filter: Filter::All,
            radius: 5.0,
        }
    }
}

impl super::WaevState {
    pub(super) fn publish_batch(&mut self, mappings: HashMap<String, NodeId>) {
        self.before_batch = Some(std::mem::replace(&mut self.mappings, mappings));
        self.match_view.filter = Filter::Matched;
    }

    pub(super) fn change_match(&mut self, action: MatchAction) -> Option<f64> {
        match action {
            MatchAction::Accept(radius) => {
                // Keep the displayed pairs until the worker consumes them.
                self.solver_settings_changed();
                return Some(radius);
            }
            MatchAction::Undo => {
                if let Some(previous) = self.before_batch.take() {
                    self.mappings = previous;
                }
                self.match_view.filter = Filter::Close;
            }
            MatchAction::Assign(id, node) => {
                self.before_batch = None;
                self.mappings.insert(id, node);
            }
            MatchAction::Clear(id) => {
                self.before_batch = None;
                self.mappings.remove(&id);
            }
        }
        self.invalidate();
        None
    }
}

impl MatchView {
    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        lists: &MatchLists,
        rows: &[NodeMatch],
        selected: &mut Option<String>,
        nodes: &[(NodeId, String)],
        can_undo: bool,
    ) -> Option<MatchAction> {
        let mut action = None;
        ui.label("Close pairs are each other's nearest available station and node. Check the names and distances first. Different radios can share coordinates.");
        ui.horizontal_wrapped(|ui| {
            ui.label("Maximum separation");
            ui.add(crate::app::ui::drag_value(&mut self.radius).range(1.0..=MAX_MATCH_METRES).speed(1.0).suffix(" m"))
                .on_hover_text("Choose 1 to 100 m. In both directions, the next candidate must be at least 25 m farther away and at least twice as far. This only changes which pairs you can accept together.");
        });
        let split = lists
            .suggestions
            .partition_point(|&i| eligible_distance(&rows[i]) <= self.radius);
        let (close, review) = lists.suggestions.split_at(split);
        ui.horizontal_wrapped(|ui| {
            for (filter, label, count, tip) in [
                (Filter::All,"All",rows.len(),"Show every station in Waev ID order."),
                (Filter::Close,"Close pairs",close.len(),"Review the pairs eligible for acceptance together, nearest first."),
                (Filter::Review,"Needs review",review.len(),"Inspect competing nodes, other suggestions within 500 m, conflicts and disabled IDs."),
                (Filter::Matched,"Matched",lists.matched.len(),"Show saved identities and assignments accepted for this session."),
                (Filter::Missing,"No candidate",lists.missing.len(),"No available node was found within 500 m. You can assign a more distant node manually."),
            ] {
                ui.selectable_value(&mut self.filter, filter, format!("{label} ({count})")).on_hover_text(tip);
            }
        });
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(!close.is_empty(), egui::Button::new(format!("Accept close pairs ({})", close.len())))
                .on_hover_text("Use all close pairs across all pages for comparison and solving in this session. This leaves the network unchanged.")
                .on_disabled_hover_text("No unassigned pairs meet the distance and separation checks.")
                .clicked() {
                action = Some(MatchAction::Accept(self.radius));
            }
            if can_undo && ui.button("Undo last batch").on_hover_text("Restore session assignments from before the last batch. Individual changes end this undo option. Applied node overrides have their own Edit → Undo command.").clicked() {
                action = Some(MatchAction::Undo);
            }
        });
        let details_anchor = ui.next_widget_position();
        if let Some(id) = selected.as_deref()
            && let Ok(i) = rows.binary_search_by(|r| r.waev_id.as_str().cmp(id))
            && let Some(choice) = details(ui, &rows[i], nodes)
        {
            action = Some(choice);
        }
        let filtered = match self.filter {
            Filter::All => None,
            Filter::Close => Some(close),
            Filter::Review => Some(review),
            Filter::Matched => Some(lists.matched.as_slice()),
            Filter::Missing => Some(lists.missing.as_slice()),
        };
        let count = filtered.map_or(rows.len(), |ids| ids.len());
        for index in page(ui, egui::Id::new(("waev_nodes_page", self.filter)), count) {
            let row = &rows[filtered.map_or(index, |ids| ids[index])];
            let label = if let Some(name) = row.node_name.as_deref() {
                let distance = row
                    .distance_m
                    .map(|d| format!(" · {d:.1} m"))
                    .unwrap_or_default();
                format!(
                    "{} · {} · {name}{distance}",
                    row.waev_id,
                    row.status.label()
                )
            } else if let Some(c) = row.candidates.first() {
                format!(
                    "{} · {} · {} ({}) · {:.1} m",
                    row.waev_id,
                    row.status.label(),
                    c.node_name,
                    c.node_id,
                    c.distance_m
                )
            } else {
                format!("{} · {}", row.waev_id, row.status.label())
            };
            if ui.selectable_label(selected.as_deref() == Some(&row.waev_id), label)
                .on_hover_text("Select this station to see its coordinates and assignments above the list, or show it on the map.").clicked() {
                *selected = Some(row.waev_id.clone());
                ui.scroll_to_rect(egui::Rect::from_min_size(details_anchor, egui::Vec2::ZERO), Some(egui::Align::Min));
            }
        }
        action
    }
}

fn details(ui: &mut egui::Ui, row: &NodeMatch, nodes: &[(NodeId, String)]) -> Option<MatchAction> {
    let mut action = None;
    ui.separator();
    ui.strong(format!(
        "{} · {:.6}, {:.6} · {}",
        row.waev_id,
        row.lat,
        row.lon,
        row.status.label()
    ));
    if let Some(name) = &row.node_name {
        ui.label(name);
    }
    if row.status == MatchStatus::Review {
        ui.label("Check the distance and nearby alternatives. This pair is too far away or lacks a clear nearest choice in both directions.");
    }
    ui.horizontal_wrapped(|ui| {
        for c in &row.candidates {
            if ui.button(format!("Assign {} ({}) · {:.1} m", c.node_name, c.node_id, c.distance_m))
                .on_hover_text("Use this node for the selected station in this session and refresh the comparison.").clicked() {
                action = Some(MatchAction::Assign(row.waev_id.clone(), c.node_id));
            }
        }
    });
    egui::CollapsingHeader::new("All enabled network nodes").show(ui, |ui| {
        for i in page(ui, egui::Id::new("waev_candidates_page"), nodes.len()) {
            let (id, name) = &nodes[i];
            if ui.button(format!("Assign {name} ({id})")).on_hover_text("Override the station assignment for this session. A node can match only one station.").clicked() {
                action = Some(MatchAction::Assign(row.waev_id.clone(), *id));
            }
        }
    }).header_response.on_hover_text("Choose any enabled radio, including those beyond 500 m.");
    if ui
        .button("Clear manual mapping")
        .on_hover_text("Remove this session's assignment. A saved identity may still match.")
        .clicked()
    {
        action = Some(MatchAction::Clear(row.waev_id.clone()));
    }
    ui.separator();
    action
}
