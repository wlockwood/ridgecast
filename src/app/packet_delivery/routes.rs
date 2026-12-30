//! Ranked delivery routes, endpoint filtering, and route selection panes.

use super::PacketDeliveryScope;
use crate::analysis::jobs::{AnalysisError, CancellationToken};
use crate::analysis::packet_delivery::routes::{
    PacketRoute, PacketRouteGraph, PacketRouteList, ROUTE_LIMIT, RouteEndpoint, RouteFilter,
};
use crate::graph::models::{NodeId, ShortnameSettings, generate_shortname};
use crate::graph::routing::MeshNetwork;
use std::sync::{Arc, mpsc};

pub(super) struct PacketRoutes {
    pub(super) graph: Arc<PacketRouteGraph>,
    pub(super) entries: Vec<RouteEndpoint>,
    pub(super) exits: Vec<RouteEndpoint>,
    pub(super) all: PacketRouteList,
}

#[derive(Default)]
pub(super) struct RouteSelection {
    filter: RouteFilter,
    index: usize,
    filtered: Option<PacketRouteList>,
    search: Option<RouteSearch>,
    error: bool,
}

struct RouteSearch {
    cancel: CancellationToken,
    rx: mpsc::Receiver<Result<PacketRouteList, AnalysisError>>,
}

impl Drop for RouteSearch {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl RouteSelection {
    fn set_filter(&mut self, filter: RouteFilter, routes: &PacketRoutes, ctx: &egui::Context) {
        *self = Self {
            filter,
            ..Self::default()
        };
        if filter == RouteFilter::default() || !routes.all.limited {
            return;
        }
        let graph = Arc::clone(&routes.graph);
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let wake = crate::app::repaint_wake(ctx);
        match std::thread::Builder::new()
            .name("packet-route-filter".into())
            .spawn(move || {
                let _ = tx.send(graph.routes(filter, &worker_cancel));
                wake.notify();
            }) {
            Ok(_) => self.search = Some(RouteSearch { cancel, rx }),
            Err(_) => self.error = true,
        }
    }

    pub(super) fn poll(&mut self, previous: &PacketRoutes) {
        let Some(search) = &self.search else { return };
        match search.rx.try_recv() {
            Ok(Ok(routes)) => {
                self.index = self
                    .selected(previous)
                    .and_then(|selected| {
                        routes
                            .paths
                            .iter()
                            .position(|path| path.repeaters == selected.repeaters)
                    })
                    .unwrap_or(0);
                self.filtered = Some(routes);
            }
            Err(mpsc::TryRecvError::Empty) => return,
            _ => self.error = true,
        }
        self.search = None;
    }

    fn list<'a>(&'a self, routes: &'a PacketRoutes) -> &'a PacketRouteList {
        self.filtered.as_ref().unwrap_or(&routes.all)
    }

    fn matching<'a>(
        &'a self,
        routes: &'a PacketRoutes,
    ) -> impl Iterator<Item = &'a Arc<PacketRoute>> {
        self.list(routes)
            .paths
            .iter()
            .filter(|path| path.matches(self.filter))
    }

    fn direct<'a>(&self, routes: &'a PacketRoutes) -> Option<&'a Arc<PacketRoute>> {
        (self.filter == RouteFilter::default())
            .then_some(routes.all.direct.as_ref())
            .flatten()
    }

    pub(super) fn selected<'a>(&'a self, routes: &'a PacketRoutes) -> Option<&'a Arc<PacketRoute>> {
        self.matching(routes)
            .chain(self.direct(routes))
            .nth(self.index)
    }
}

#[derive(Clone, Copy)]
pub(super) struct RouteNames<'a> {
    pub(super) mesh: &'a MeshNetwork,
    pub(super) settings: &'a ShortnameSettings,
}

impl RouteNames<'_> {
    fn short_name(self, id: NodeId) -> Option<String> {
        self.mesh
            .get_node(id)
            .map(|node| node.short_string(self.settings))
    }

    fn short_path(self, route: &PacketRoute) -> String {
        route
            .repeaters
            .iter()
            .map(|&id| self.short_name(id))
            .collect::<Option<Vec<_>>>()
            .map_or_else(|| route.label.clone(), |names| names.join(" → "))
    }
}

fn route_columns(ui: &mut egui::Ui, contents: impl FnOnce(&mut [egui::Ui; 3])) {
    let available = ui.available_rect_before_wrap();
    let gap = ui.spacing().item_spacing.x;
    let width = (available.width() - 2.0 * gap).max(0.0);
    let mut left = available.left();
    let mut columns = [0.23, 0.54, 0.23].map(|fraction| {
        let column_width = width * fraction;
        let rect = egui::Rect::from_min_max(
            egui::pos2(left, available.top()),
            egui::pos2(left + column_width, available.bottom()),
        );
        left += column_width + gap;
        let mut column = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down_justified(egui::Align::Min)),
        );
        column.set_width(column_width);
        column.set_clip_rect(ui.clip_rect().intersect(rect));
        column
    });
    contents(&mut columns);
    let height = columns
        .iter()
        .map(|column| column.min_size().y)
        .fold(0.0, f32::max);
    ui.advance_cursor_after_rect(egui::Rect::from_min_size(
        available.min,
        egui::vec2(available.width(), height),
    ));
}

pub(super) fn show_routes_tab(
    ui: &mut egui::Ui,
    routes: &PacketRoutes,
    selection: &mut RouteSelection,
    scope: PacketDeliveryScope,
    names: RouteNames<'_>,
) {
    let is_circle = scope == PacketDeliveryScope::TargetCircle;
    let outcome = if is_circle {
        "Mean delivery chance across all evaluated circle cells, including unreached cells. The map traces the last hop to the cell with the strongest signal margin."
    } else {
        "Estimated chance this individual route delivers the packet to the target."
    };
    let mut filter = selection.filter;
    let matching: Vec<_> = selection.matching(routes).collect();
    let direct = selection.direct(routes);
    let has_matches = !matching.is_empty();
    let mut highlighted = selection.index;

    route_columns(ui, |panes| {
        show_route_endpoints(
            &mut panes[0],
            ("Entry repeaters", "Any entry"),
            &routes.entries,
            &mut filter.entry,
            "Repeaters that can hear the origin under the selected hop policy.",
            "First-hop chance",
            names,
        );

        let ui = &mut panes[1];
        ui.strong("Between paths").on_hover_text(format!(
            "{outcome} Each path uses directed hops and visits each repeater at most once."
        ));
        ui.label(format!("{} shown", matching.len()))
            .on_hover_text(outcome);
        if matching.is_empty() && direct.is_none() {
            ui.label(if selection.search.is_some() {
                "Finding matching paths…"
            } else if selection.error {
                "Route search unavailable."
            } else {
                "No matching delivery paths."
            });
        } else if has_matches {
            egui::ScrollArea::vertical()
                .id_salt(("pd_between", filter.entry, filter.exit))
                .auto_shrink([false, true])
                .max_height(224.0)
                .show_rows(ui, ui.spacing().interact_size.y, matching.len(), |ui, rows| {
                    for i in rows {
                        let route = matching[i];
                        let label = route_list_label(route.probability, &names.short_path(route));
                        let tooltip = format!(
                            "Origin → {} → Target\n{} · {} radio hops. {} Click to trace this path on the map.",
                            route.label,
                            route_probability_detail(route.probability),
                            route.hops.len(),
                            outcome,
                        );
                        if route_row(ui, highlighted == i, label, tooltip) {
                            highlighted = i;
                        }
                    }
                });
        }
        if let Some(path) = direct
            && route_row(
                ui,
                highlighted == matching.len(),
                route_list_label(path.probability, "Direct delivery"),
                format!(
                    "Origin → Target in one hop. {}. {outcome} Click to trace direct delivery on the map.",
                    route_probability_detail(path.probability)
                ),
            )
        {
            highlighted = matching.len();
        }

        show_route_endpoints(
            &mut panes[2],
            ("Exit repeaters", "Any exit"),
            &routes.exits,
            &mut filter.exit,
            if is_circle {
                "Repeaters with a usable last hop to one or more evaluated circle cells. The displayed last-hop chance averages across all evaluated cells."
            } else {
                "Repeaters that can deliver directly to the target under the selected hop policy."
            },
            if is_circle {
                "Mean last-hop chance"
            } else {
                "Last-hop chance"
            },
            names,
        );
    });

    if filter != selection.filter {
        selection.set_filter(filter, routes, ui.ctx());
    } else {
        selection.index = highlighted;
    }
    if let Some(path) = selection.selected(routes)
        && !path.repeaters.is_empty()
    {
        ui.monospace(format!("Origin → {} → Target", names.short_path(path)))
            .on_hover_text(format!("Origin → {} → Target", path.label));
    }
    if selection.search.is_some() {
        if has_matches {
            ui.label("Finding more matching paths…");
        }
    } else if selection.error {
        ui.label("Showing available matches. Change or clear a repeater filter to retry.");
    } else if selection.list(routes).limited {
        ui.label(format!("Showing up to {ROUTE_LIMIT} paths. Filter by repeater to explore more."))
            .on_hover_text("Search is bounded on dense meshes. The most reliable matching path is always included when one exists.");
    }
}

fn show_route_endpoints(
    ui: &mut egui::Ui,
    title_and_filter: (&str, &str),
    rows: &[RouteEndpoint],
    selected: &mut Option<NodeId>,
    description: &str,
    hop_label: &str,
    names: RouteNames<'_>,
) {
    let (title, any) = title_and_filter;
    ui.strong(title).on_hover_text(description);
    if ui
        .add(crate::app::ui::selection_button(selected.is_none(), any))
        .on_hover_text(format!("Clear this filter. {description}"))
        .clicked()
    {
        *selected = None;
    }
    if rows.is_empty() {
        ui.label("No usable hops.").on_hover_text(description);
    }
    egui::ScrollArea::vertical()
        .id_salt(title)
        .auto_shrink([false, true])
        .max_height(224.0)
        .show_rows(ui, ui.spacing().interact_size.y, rows.len(), |ui, range| {
            for row in &rows[range] {
                let selected_here = *selected == Some(row.node_id);
                let shortname = names.short_name(row.node_id)
                    .unwrap_or_else(|| generate_shortname(&row.name, names.settings));
                if route_row(
                    ui,
                    selected_here,
                    route_list_label(row.delivery_probability, &shortname),
                    format!(
                        "{}\n{hop_label} {}. Best complete delivery chance {}. Click to filter between paths. Click again to clear.",
                        row.name, route_probability_detail(row.hop_probability), route_probability_detail(row.delivery_probability),
                    ),
                ) {
                    *selected = (!selected_here).then_some(row.node_id);
                }
            }
        });
}

fn route_row(ui: &mut egui::Ui, selected: bool, label: String, tooltip: String) -> bool {
    ui.add(
        egui::Button::selectable(selected, egui::RichText::new(label).monospace())
            .truncate()
            .min_size(egui::vec2(
                ui.available_width(),
                ui.spacing().interact_size.y,
            )),
    )
    .on_hover_text(tooltip)
    .clicked()
}

fn route_list_label(prob: f64, name: &str) -> String {
    let percent = format!("{:.0}%", prob * 100.0);
    format!("{percent:>5}  {name}")
}

fn route_probability_detail(prob: f64) -> String {
    if prob > 0.0 && prob < 0.0001 {
        "<0.01%".to_string()
    } else {
        format!("{:.2}%", prob * 100.0)
    }
}
