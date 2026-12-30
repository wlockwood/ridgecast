//! Controls for a frozen willing-host study. Rendering and row selection never
//! change radio membership or submit another propagation job.
use super::{
    AnalysisKindUi, AnalysisOutcome,
    results::{qualified, study_label},
};
use crate::{
    analysis::{
        assumptions::ServiceObjective,
        build_options::{BuildObjective, BuildSettings, ComparisonTable, MAX_PROPOSALS, Overlay},
        jobs::{AnalysisError, CancellationToken},
    },
    app::RidgeCastApp,
    engine::site_finder::constraints::PlacementInput,
    graph::models::NodeId,
};
use eframe::egui;
use std::{collections::HashMap, sync::Arc};

#[derive(Default)]
pub(super) struct Controls {
    pub sensitivity: super::sensitivity::Controls,
    pub open: bool,
    pub settings: BuildSettings,
    pub use_placement: bool,
    pub pending_placement: Option<PlacementInput>,
    pub pending: Option<(BuildSettings, Vec<NodeId>)>,
    pub selected: Option<usize>,
}

pub(crate) struct Display {
    pub(super) table: ComparisonTable,
    index: Arc<HashMap<(i32, i32), usize>>,
}

impl Display {
    pub(super) fn new(
        table: ComparisonTable,
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        let mut index = HashMap::with_capacity(table.grid.len());
        for (i, &id) in table.grid.iter().enumerate() {
            if i % 1024 == 0 {
                cancel.check()?;
            }
            index.insert(id, i);
        }
        Ok(Self {
            table,
            index: Arc::new(index),
        })
    }
}

impl RidgeCastApp {
    pub(super) fn capture_build_placement(&self) -> Result<Option<PlacementInput>, String> {
        if !self.analysis.builds.use_placement {
            return Ok(None);
        }
        let rules = &self.site_settings.placement;
        if !rules.active() {
            return Err(
                "Configure placement constraints in Site Finder or turn off placement checks."
                    .into(),
            );
        }
        PlacementInput::capture(rules, &self.vectors.overlays).map(Some)
    }

    pub(super) fn build_placement_stale(&self, report: &Display) -> bool {
        match &report.table.placement {
            None => self.analysis.builds.use_placement,
            Some(screen) => {
                !self.analysis.builds.use_placement
                    || !screen.current(
                        &self.site_settings.placement,
                        &self.vectors.overlays,
                        &self.terrain_manager,
                    )
            }
        }
    }

    fn build_blocker(&self) -> Option<String> {
        let Some(live) = self.ready_service_data() else {
            return Some(super::readiness::CHECKING_CROPS.into());
        };
        self.build_blocker_at(live)
    }

    pub(super) fn build_blocker_at(&self, live: [u64; 4]) -> Option<String> {
        let ids = &self.selection.selected_nodes;
        if ids.len() > MAX_PROPOSALS {
            return Some("Choose a shortlist of at most ten willing hosts.".into());
        }
        if let Err(error) = self
            .analysis
            .builds
            .settings
            .preflight(&self.mesh, &ids.iter().copied().collect::<Vec<_>>())
        {
            return Some(error.to_string());
        }
        if let Err(error) = self.capture_build_placement() {
            return Some(error);
        }
        let settings = self.analysis.builds.settings;
        if settings.service == ServiceObjective::HubConnected {
            if let Some(reason) = self.analysis_link_graph_blocker() {
                return Some(reason.into());
            }
            if let Err(e) = crate::analysis::comparison::check_threshold(
                self.mesh.config.snr_color_marginal,
                self.analysis.policy().minimum_margin_db_tenths,
            ) {
                return Some(e.to_string());
            }
        }
        let Some(input) = self.service_input_at(live) else {
            return Some(
                "Calculate two-way coverage for all enabled radios with Solve together.".into(),
            );
        };
        crate::analysis::evidence::check_storage(input.cells.len(), self.mesh.node_count())
            .and_then(|_| {
                crate::analysis::build_options::check_storage(
                    input.cells.len(),
                    ids.len(),
                    settings.budget,
                )
            })
            .err()
            .map(|e| e.to_string())
    }

    pub(super) fn build_request_changed(&self) -> bool {
        let state = &self.analysis;
        state.builds.pending.as_ref().is_none_or(|(settings, ids)| {
            settings != &state.builds.settings
                || ids.len() != self.selection.selected_nodes.len()
                || ids
                    .iter()
                    .any(|id| !self.selection.selected_nodes.contains(id))
        }) || !self
            .capture_build_placement()
            .is_ok_and(|now| now == state.builds.pending_placement)
            || state.pending_direction != state.direction
            || state
                .pending_profile
                .as_ref()
                .is_none_or(|profile| profile.minimum_margin_db != state.minimum_margin_db)
    }

    pub(super) fn build_controls_ui(&mut self, ui: &mut egui::Ui) -> egui::Response {
        ui.separator();
        ui.horizontal(|ui| {
            ui.strong("Compare Builds");
            if ui
                .small_button("Hide controls")
                .on_hover_text("Keep the result and hide setup. Reopen from Planning.")
                .clicked()
            {
                self.analysis.builds.open = false;
            }
        });
        ui.label("Select 1–10 willing hosts on the map. All selected repeaters are proposals. All other enabled radios form the baseline.");
        ui.label("Calculate two-way coverage together with every site enabled. Connected service also requires All Links and a baseline hub. It rechecks all directions with cached terrain.");
        ui.checkbox(&mut self.analysis.builds.use_placement, "Use Site Finder placement constraints")
            .on_hover_text("Check proposed sites and pairs against the current Site Finder rules. All selected sites stay out of the baseline.");
        if self.analysis.builds.use_placement {
            ui.label("Only exact matches to declared willing host points supply permission. Missing required evidence keeps an option out of the ranking.");
            if let Some(kits) = self.site_settings.placement.kits {
                ui.label(format!(
                    "Site Finder allows up to {kits} kits. Both kit limits apply."
                ));
            }
        }
        let settings = &mut self.analysis.builds.settings;
        ui.horizontal_wrapped(|ui| {
            ui.label("Maximum kits");
            for n in 0..=2 {
                ui.radio_value(&mut settings.budget, n, n.to_string())
                    .on_hover_text(
                        "Include all options through this many kits. Zero shows only the baseline.",
                    );
            }
        });
        ui.horizontal_wrapped(|ui| {
            for objective in [ServiceObjective::HubConnected, ServiceObjective::Local] {
                ui.radio_value(&mut settings.service, objective, objective.label())
                    .on_hover_text("Connected requires a path to the backbone. Local counts all active repeaters.");
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Rank by");
            for objective in [
                BuildObjective::Cells,
                BuildObjective::Population,
                BuildObjective::Facilities,
            ] {
                ui.radio_value(&mut settings.objective, objective, objective.label())
                    .on_hover_text(
                        "Rank complete totals. Ties prefer fewer kits, then lower site IDs.",
                    );
            }
        });
        let reason = if self.analysis.running == Some(AnalysisKindUi::CompareBuilds) {
            Some("Comparison running.".into())
        } else {
            self.build_blocker()
        };
        let label = format!(
            "Compare builds ({} selected)",
            self.selection.selected_nodes.len()
        );
        let button = ui.add_enabled(reason.is_none(), egui::Button::new(label))
            .on_hover_text("Compare fixed radios and links without changing the project. No membership-dependent interference is modeled.");
        if button.clicked() {
            self.start_analysis(ui.ctx(), AnalysisKindUi::CompareBuilds);
        }
        if let Some(reason) = reason {
            ui.weak(&reason);
            button.on_disabled_hover_text(reason)
        } else {
            button
        }
    }

    pub(crate) fn build_preview(&self) -> Option<Preview> {
        if let Some(row) = self.finalist_preview() {
            return Some(Preview {
                index: row.grid.clone(),
                masks: row.overlay.clone(),
                radius: row.coverage.radius_m,
            });
        }
        let (report, selected) = self.current_build_row()?;
        let row = report.table.rows.get(selected)?;
        Some(Preview {
            index: report.index.clone(),
            masks: row.overlay.clone(),
            radius: row.gain.radius_m?,
        })
    }

    pub(super) fn current_build_row(&self) -> Option<(&Display, usize)> {
        let state = &self.analysis;
        let selected = state.builds.selected?;
        let AnalysisOutcome::Builds(report) = state.outcome.as_ref()? else {
            return None;
        };
        if !state.show_window
            || self.build_placement_stale(report)
            || (report.table.service == ServiceObjective::HubConnected
                && self.analysis_link_graph_blocker().is_some())
            || self.study_changed(
                AnalysisKindUi::CompareBuilds,
                state.outcome_fingerprint,
                None,
                state.outcome_coverage_version,
                self.ready_service_data()?,
            )
            || state.outcome_propagation.as_ref() != Some(&self.radio_settings.propagation_settings)
            || state.outcome_land_cover.as_ref() != Some(&self.land_cover_config)
        {
            return None;
        }
        report
            .table
            .rows
            .get(selected)
            .map(|_| (report.as_ref(), selected))
    }
}

fn site_ids(sites: &[NodeId]) -> String {
    sites
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(";")
}

pub(super) fn display(ui: &mut egui::Ui, report: &Display, selected: &mut Option<usize>) {
    let table = &report.table;
    ui.label(format!(
        "Up to {} kits · {} · {}. Baseline excludes all listed proposals.",
        table.budget,
        table.service.label(),
        table.objective.label()
    ));
    if let Some(receipt) = table.link_receipt {
        ui.label(format!(
            "Rechecked {} directions · link retention cutoff {} dB · study margin {:.1} dB",
            receipt.checked_directions,
            receipt.retention_cutoff_db,
            f64::from(table.study.minimum_margin_db_tenths) / 10.
        ));
    } else {
        ui.label("Local service ignores inter-site links.");
    }
    ui.label("Only repeaters relay and serve cells. Check permission and verify finalists independently. Keep the JSON report with the CSV for source receipts.");
    let hosts = table
        .proposals
        .iter()
        .map(|(id, name)| format!("#{id} {name}"))
        .collect::<Vec<_>>()
        .join(", ");
    ui.label(format!(
        "{} baseline radios · Proposals {hosts}",
        table.baseline_ids.len()
    ));
    if let Some(row) = table.rows.first() {
        study_label(ui, &row.gain);
    }
    if !table.ranking_available {
        ui.strong("Incomplete objective. Listed by kit count and IDs only.");
    }
    if let Some(screen) = &table.placement {
        use crate::analysis::build_options::PlacementStatus;
        ui.label(format!(
            "{} of {} sites passed the modeled placement limits at run time. {}",
            screen.eligible_ids.len(),
            table.proposals.len(),
            if screen.eligible_sites_match_hosts {
                "Passed sites matched declared willing hosts."
            } else {
                "Permission unverified."
            }
        ));
        for decision in &screen.decisions {
            let label = match decision.status {
                PlacementStatus::Excluded => "Excluded",
                PlacementStatus::NeedsReview => "Needs review",
                PlacementStatus::Eligible => continue,
            };
            ui.label(format!(
                "{label} {} · {}",
                site_ids(&decision.sites),
                decision.reason.trim_start_matches("Needs review: ")
            ));
        }
    } else {
        ui.label("Placement constraints off. Permission unverified.");
        for exclusion in &table.exclusions {
            ui.label(format!(
                "Excluded {} · {}",
                site_ids(&exclusion.sites),
                exclusion.reason
            ));
        }
    }
    ui.label("Select a row to replace RF shading on the map while this window is open. Select again to clear. Stale previews are hidden.");
    ui.horizontal_wrapped(|ui| {
        for (i, label) in ["Gained", "Lost", "Same", "Unknown"]
            .into_iter()
            .enumerate()
        {
            ui.colored_label(COLORS[i], label);
        }
    });
    const HELP: &str = "Toggle the map. Same includes unchanged gaps. Local + counts the proposal footprint outside baseline service.";
    egui::Grid::new("builds_table")
        .striped(true)
        .show(ui, |ui| {
            let headers = [
                "Build",
                "Cells +",
                "People +",
                "Facilities +",
                "Cells −",
                "Same",
                "Unknown",
                "Local +",
                "Gaps",
            ];
            for title in headers {
                ui.strong(title);
            }
            ui.end_row();
            for (i, row) in table.rows.iter().enumerate() {
                let label = if row.sites.is_empty() {
                    "Baseline".into()
                } else {
                    row.sites
                        .iter()
                        .map(|id| format!("#{id}"))
                        .collect::<Vec<_>>()
                        .join(" + ")
                };
                let active = *selected == Some(i);
                if ui
                    .selectable_label(active, label)
                    .on_hover_text(HELP)
                    .clicked()
                {
                    *selected = (!active).then_some(i);
                }
                let gain = &row.gain;
                ui.label(qualified(gain.affected_cells, gain.coverage_status));
                let people = gain.known_population.map(|n| {
                    if n > 0. && n < 0.01 {
                        format!("{n:.2e}")
                    } else {
                        format!("{n:.2}")
                    }
                });
                ui.label(qualified(people, gain.population_status));
                ui.label(qualified(gain.facilities_affected, gain.facility_status));
                ui.label(qualified(row.loss.affected_cells, row.loss.coverage_status));
                ui.label(row.unchanged_cells.to_string());
                ui.label(
                    gain.unknown_cells
                        .map_or_else(|| "Unavailable".into(), |n| n.to_string()),
                );
                ui.label(qualified(
                    row.local_footprint.affected_cells,
                    row.local_footprint.coverage_status,
                ));
                ui.label(qualified(
                    row.remaining_gaps.affected_cells,
                    row.remaining_gaps.coverage_status,
                ));
                ui.end_row();
            }
        });
}

pub(super) fn csv(table: &ComparisonTable) -> String {
    use crate::analysis::export::{SERVICE_COLUMNS, service_fields};
    let mut csv = format!(
        "build_schema,objective,ranking_available,service,budget,proposals,sites,reconnected,gained_cells,lost_cells,same_cells,local_cells,remaining_gaps,{}\n",
        SERVICE_COLUMNS
    );
    let proposals = site_ids(&table.proposals.keys().copied().collect::<Vec<_>>());
    let exact = |n: Option<u64>| n.map(|n| n.to_string()).unwrap_or_default();
    for (i, row) in table.rows.iter().enumerate() {
        csv.push_str(&format!(
            "{},{:?},{},{:?},{},{},{},{},{},{},{},{},{},{}\n",
            table.schema,
            table.objective,
            table.ranking_available,
            table.service,
            table.budget,
            proposals,
            site_ids(&row.sites),
            site_ids(&row.reconnected),
            exact(row.gain.exact_cells()),
            exact(row.loss.exact_cells()),
            row.unchanged_cells,
            exact(row.local_footprint.exact_cells()),
            exact(row.remaining_gaps.exact_cells()),
            service_fields(&row.gain, Some(&table.study), i == 0)
        ));
    }
    csv
}

const COLORS: [egui::Color32; 4] = [
    egui::Color32::from_rgb(34, 190, 106),
    egui::Color32::from_rgb(236, 80, 67),
    egui::Color32::from_rgb(115, 151, 187),
    egui::Color32::from_rgb(232, 171, 48),
];

pub(crate) struct Preview {
    index: Arc<HashMap<(i32, i32), usize>>,
    masks: Arc<Overlay>,
    radius: f64,
}

impl Preview {
    /// Bound the projected geometry per frame, including at world zoom.
    /// Never subsample away a gap or show a partial viewport as complete.
    pub(crate) fn paint(&self, ui: &egui::Ui, rect: egui::Rect, projector: &walkers::Projector) {
        use crate::engine::site_finder::{hex_cell_polygon, latlon_to_hex_global};
        use walkers::Position;
        const MAX: usize = 2048;
        let paint = |q, r, i| {
            let category = if self.masks.unknown.get_bit(i) {
                3
            } else if self.masks.gained.get_bit(i) {
                0
            } else if self.masks.lost.get_bit(i) {
                1
            } else {
                2
            };
            let vertices = hex_cell_polygon(q, r, self.radius)
                .map(|(lat, lon)| projector.project(Position::new(lon, lat)).to_pos2());
            ui.painter().add(egui::Shape::convex_polygon(
                vertices.to_vec(),
                COLORS[category].gamma_multiply(0.65),
                egui::Stroke::NONE,
            ));
        };
        if self.index.len() <= MAX {
            for (&(q, r), &i) in self.index.iter() {
                paint(q, r, i);
            }
            return;
        }
        let corner = |xy: egui::Pos2| {
            let geo = projector.unproject(xy.to_vec2());
            latlon_to_hex_global(geo.y(), geo.x(), self.radius)
        };
        let (left, top) = corner(rect.left_top());
        let (right, bottom) = corner(rect.right_bottom());
        let qs = left.saturating_sub(2)..=right.saturating_add(2);
        let rs = bottom.saturating_sub(2)..=top.saturating_add(2);
        if qs.is_empty() || rs.is_empty() || qs.size_hint().0.saturating_mul(rs.size_hint().0) > MAX
        {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "Zoom in to see build changes",
                egui::FontId::proportional(18.),
                ui.visuals().text_color(),
            );
            return;
        }
        for q in qs {
            for r in rs.clone() {
                if let Some(&i) = self.index.get(&(q, r)) {
                    paint(q, r, i);
                }
            }
        }
    }
}
#[cfg(test)]
pub(super) fn exercise(app: &mut RidgeCastApp, ctx: &egui::Context) {
    use crate::app::test_frame::RunTestFrame;
    ctx.set_pixels_per_point(2.);
    let frame = |app: &mut RidgeCastApp, events| {
        let mut button = None;
        let output = ctx.run_test_frame(
            egui::RawInput {
                time: Some(ctx.input(|i| i.time) + 0.3),
                events,
                ..Default::default()
            },
            |ui| button = Some(app.build_controls_ui(ui)),
        );
        (button.unwrap(), output)
    };
    app.selection.selected_nodes.clear();
    assert!(!frame(app, vec![]).0.enabled());
    app.selection.selected_nodes.insert(7);
    let (button, out) = frame(app, vec![]);
    assert!(button.enabled(), "{:?}", app.build_blocker());
    let click = |app: &mut RidgeCastApp, label: &str| {
        let pos = out
            .shapes
            .iter()
            .find_map(|s| {
                if let egui::Shape::Text(t) = &s.shape
                    && t.galley.text() == label
                {
                    Some(t.visual_bounding_rect().center())
                } else {
                    None
                }
            })
            .unwrap();
        frame(app, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            frame(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
        }
    };
    let toggle = "Use Site Finder placement constraints";
    assert!(!app.analysis.builds.use_placement);
    click(app, toggle);
    assert!(app.analysis.builds.use_placement);
    assert!(!frame(app, vec![]).0.enabled());
    assert!(app.build_blocker().unwrap().contains("Site Finder"));
    click(app, toggle);
    assert!(!app.analysis.builds.use_placement);
    click(app, "1");
    assert_eq!(app.analysis.builds.settings.budget, 1);
    frame(app, vec![egui::Event::PointerMoved(button.rect.center())]);
    frame(app, vec![]);
    let (button, help) = frame(app, vec![]);
    assert!(help.shapes.iter().any(
        |s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains("fixed radios"))
    ));
    button.request_focus();
    frame(
        app,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert_eq!(app.analysis.running, Some(AnalysisKindUi::CompareBuilds));
    assert!(!frame(app, vec![]).0.enabled());
}

#[test]
fn build_pairs_overlay_uses_all_four_verdicts() {
    use crate::{analysis::coverage::DenseBitSet, app::test_frame::RunTestFrame};
    let mask = |i| {
        let mut m = DenseBitSet::new(4);
        m.set_bit(i);
        m
    };
    let preview = Preview {
        index: Arc::new(HashMap::from([
            ((-1, 0), 0),
            ((0, 0), 1),
            ((1, 0), 2),
            ((2, 0), 3),
        ])),
        masks: Arc::new(Overlay {
            gained: mask(0),
            lost: mask(1),
            unknown: mask(3),
        }),
        radius: 100.,
    };
    let ctx = egui::Context::default();
    ctx.set_pixels_per_point(2.);
    let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
        let center = walkers::lat_lon(0., 0.);
        let mut memory = walkers::MapMemory::default();
        memory.center_at(center);
        memory.set_zoom(14.).unwrap();
        let rect = ui.clip_rect();
        let projector = walkers::Projector::new(rect, &memory, center);
        preview.paint(ui, rect, &projector);
    });
    for color in COLORS {
        assert!(output.shapes.iter().any(|s|matches!(&s.shape,egui::Shape::Path(path) if path.points.len()==6 && path.fill==color.gamma_multiply(0.65))));
    }
}
