use super::AnalysisKindUi;
use crate::analysis::readiness::{self, AnalysisNeed, MAX_CANDIDATES, participant};
use crate::app::RidgeCastApp;
use crate::graph::models::NodeId;
use eframe::egui;

pub(super) const CHECKING_CROPS: &str = "Checking land-cover data. Wait for the refresh to finish.";

impl AnalysisKindUi {
    pub(super) fn need(
        self,
        selected: &[NodeId],
        candidate_pair: (Option<NodeId>, Option<NodeId>),
        facilities: bool,
    ) -> AnalysisNeed<'_> {
        let candidates = self == Self::RankCandidates;
        AnalysisNeed {
            backbone: !self.needs_pair()
                && !matches!(
                    self,
                    Self::RadioCheck
                        | Self::RepeaterConflicts
                        | Self::ServiceArea
                        | Self::RouteCoverage
                        | Self::CompareBuilds
                ),
            require_target: self.needs_single_node(),
            target: selected
                .first()
                .copied()
                .filter(|_| self.needs_single_node()),
            candidates: candidates.then_some(selected),
            require_route: self.needs_pair(),
            route: if candidates {
                candidate_pair
            } else if self.needs_pair() {
                (selected.first().copied(), selected.get(1).copied())
            } else {
                (None, None)
            },
            service: self.needs_coverage(),
            facilities: matches!(
                self,
                Self::PopulationService
                    | Self::FacilityService
                    | Self::RankCandidates
                    | Self::GroupOutage
                    | Self::CompareBuilds
            )
            .then_some(facilities),
            coverage: None,
        }
    }
}

/// One precondition of an analysis command, and whether it currently holds.
pub(super) struct Requirement {
    met: bool,
    /// A required condition blocks the command; an optional one only degrades
    /// the result, and the tooltip labels it as such.
    required: bool,
    text: String,
}

/// Fingerprints the parts of a mesh an analysis depends on.
///
/// Graph mutation identity and frequency are read in constant time. Authored
/// configuration, document replacement and geodata revisions are combined by
/// `analysis_fingerprint`, so checking a live worker never traverses its graph.
pub(super) fn fingerprint_of(mesh: &crate::graph::routing::MeshNetwork) -> u64 {
    mesh.topology_revision()
        .wrapping_add(mesh.frequency_mhz.to_bits().rotate_left(7))
}

/// Hover text for a menu command: what it does, then what it needs.
pub(super) fn describe_requirements(description: &str, requirements: &[Requirement]) -> String {
    let mut text = description.to_string();
    text.push_str("\n\nRequires:");
    for requirement in requirements {
        text.push_str("\n  ");
        text.push(if requirement.met { '✔' } else { '✖' });
        text.push(' ');
        text.push_str(&requirement.text);
        if !requirement.required {
            text.push_str(" (optional)");
        }
    }
    text
}

impl Requirement {
    fn new(met: bool, text: String) -> Self {
        Self {
            met,
            required: true,
            text,
        }
    }

    fn optional(met: bool, text: String) -> Self {
        Self {
            met,
            required: false,
            text,
        }
    }

    pub(super) fn blocking(&self) -> bool {
        self.required && !self.met
    }
}

pub(super) fn incomplete_link_graph_reason(
    is_calculating: bool,
    links_superseded: bool,
    links_inputs: Option<&str>,
) -> Option<&'static str> {
    if is_calculating {
        Some("Wait for the link calculation to finish.")
    } else if links_superseded {
        Some("Link calculation was interrupted. Use Analysis → Recalculate → All Links.")
    } else if links_inputs.is_none() {
        Some("Calculate the current link graph using Analysis → Recalculate → All Links.")
    } else {
        None
    }
}

pub(super) fn apply_route_swap(
    pair: (NodeId, NodeId),
    epoch: u64,
    route_swap: Option<(u64, (NodeId, NodeId))>,
) -> (NodeId, NodeId) {
    if route_swap == Some((epoch, pair)) {
        (pair.1, pair.0)
    } else {
        pair
    }
}

impl RidgeCastApp {
    /// Cheap fingerprint of the parts of the mesh an analysis depends on, used
    /// to mark a result stale when the network changes underneath it.
    pub(super) fn analysis_fingerprint(&self, [_, terrain, land, dsm]: [u64; 4]) -> u64 {
        fingerprint_of(&self.mesh)
            .wrapping_add(self.network_document.epoch.rotate_left(11))
            .wrapping_add(self.network_document.revision.rotate_left(17))
            .wrapping_add(terrain.rotate_left(23))
            .wrapping_add(land.rotate_left(29))
            .wrapping_add((self.population_manager.data_revision() as u64).rotate_left(31))
            .wrapping_add(dsm.rotate_left(37))
    }

    pub(crate) fn analysis_link_graph_blocker(&self) -> Option<&'static str> {
        incomplete_link_graph_reason(
            self.link_run.is_calculating,
            self.link_run.links_superseded,
            self.mesh.links_inputs.as_deref(),
        )
    }

    pub(super) fn analysis_route_selection(&self) -> Option<(NodeId, NodeId)> {
        crate::app::independent_paths::selected_pair(
            &self.selection.selected_node_recency,
            &self.selection.selected_nodes,
        )
    }

    pub(super) fn analysis_route_pair(&self, pair: (NodeId, NodeId)) -> (NodeId, NodeId) {
        apply_route_swap(pair, self.network_document.epoch, self.analysis.route_swap)
    }

    pub(super) fn analysis_route_direction_ui(&mut self, ui: &mut egui::Ui) {
        let Some(selection) = self.analysis_route_selection() else {
            return;
        };
        let (source, destination) = self.analysis_route_pair(selection);
        let label = |id| {
            self.mesh
                .get_node(id)
                .map_or_else(|| format!("Node {id}"), |node| node.active_name())
        };
        ui.label(format!("Source  {}", label(source)));
        ui.label(format!("Destination  {}", label(destination)));
        if ui
            .button("Swap direction")
            .on_hover_text("Use the destination as the source for the next route search. Radio links can work in only one direction.")
            .clicked()
        {
            self.analysis.route_swap = (selection == (source, destination))
                .then_some((self.network_document.epoch, selection));
        }
    }

    /// Every precondition a command has, satisfied or not.
    ///
    /// The list is complete rather than short-circuiting on the first failure:
    /// a menu item that reveals one missing thing at a time makes the user
    /// discover its requirements by trial and error. The tooltip shows all of
    /// them with their current state, so what is missing is visible at a glance.
    pub(super) fn analysis_requirements(&self, kind: AnalysisKindUi) -> Vec<Requirement> {
        let Some(live) = self.ready_service_data() else {
            return vec![Requirement::new(false, CHECKING_CROPS.into())];
        };
        self.analysis_requirements_at(kind, live)
    }

    fn analysis_requirements_at(&self, kind: AnalysisKindUi, live: [u64; 4]) -> Vec<Requirement> {
        if kind == AnalysisKindUi::RepeaterConflicts {
            return vec![Requirement::new(
                self.mesh
                    .nodes()
                    .filter(|n| {
                        n.enabled
                            && n.node_type != crate::graph::models::NodeType::Marker
                            && n.repeater_record(&self.mesh).is_some()
                    })
                    .take(2)
                    .count()
                    == 2,
                "At least two active repeaters with records".to_string(),
            )];
        }
        if matches!(
            kind,
            AnalysisKindUi::ServiceArea | AnalysisKindUi::RouteCoverage
        ) {
            return vec![
                if kind == AnalysisKindUi::RouteCoverage {
                    Requirement::new(self.route_ready(), self.route_requirement().into())
                } else {
                    Requirement::new(
                        self.area_layer().is_some(),
                        "Choose an available vector layer with polygons.".into(),
                    )
                },
                Requirement::new(
                    self.service_input_at(live).is_some(),
                    "Solve two-way coverage for all enabled radios together.".into(),
                ),
            ];
        }
        if kind == AnalysisKindUi::RadioCheck {
            // An incomplete graph only disables hop counts. Power and timing
            // need a radio, never a backbone or an existing link calculation.
            return vec![Requirement::new(
                self.mesh
                    .nodes()
                    .any(|n| n.enabled && n.node_type != crate::graph::models::NodeType::Marker),
                "At least one enabled radio".to_string(),
            )];
        }
        if kind == AnalysisKindUi::CompareBuilds {
            let failure = self.build_blocker_at(live);
            return vec![Requirement::new(
                failure.is_none(),
                failure.unwrap_or_else(|| "Ready for comparison.".into()),
            )];
        }
        let mut requirements = Vec::new();

        let enabled_nodes = self.mesh.nodes().filter(|n| participant(n)).count();
        requirements.push(Requirement::new(
            enabled_nodes >= 2,
            format!("At least two enabled nodes ({enabled_nodes} present)"),
        ));

        let link_blocker = self.analysis_link_graph_blocker();
        let link_status = link_blocker.unwrap_or_else(|| {
            if self.mesh.links().next().is_none() {
                "Current link calculation complete with no viable links."
            } else {
                "Current link calculation complete."
            }
        });
        requirements.push(Requirement::new(
            link_blocker.is_none(),
            link_status.to_string(),
        ));

        let selected = self.selection.selected_nodes.len();
        let limit = if kind == AnalysisKindUi::RankCandidates {
            MAX_CANDIDATES
        } else {
            2
        };
        let ids = if (kind.needs_pair()
            || kind.needs_single_node()
            || kind == AnalysisKindUi::RankCandidates)
            && selected <= limit
        {
            self.selection
                .selected_nodes
                .iter()
                .copied()
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let need = kind.need(
            &ids,
            (
                self.analysis.candidate_route_source,
                self.analysis.candidate_route_destination,
            ),
            self.mesh.config.facilities.is_some(),
        );
        let issues = readiness::preflight(&self.mesh, &need)
            .err()
            .unwrap_or_default();
        if need.backbone {
            requirements.push(Requirement::new(
                !issues
                    .iter()
                    .any(|i| i.field == readiness::AnalysisField::Backbone),
                "At least one enabled radio marked Backbone Hub in its edit window".into(),
            ));
        }
        for issue in issues {
            if issue.field != readiness::AnalysisField::Backbone {
                requirements.push(Requirement::new(false, issue.to_string()));
            }
        }
        if need.facilities.is_some() {
            requirements.push(Requirement::optional(
                self.mesh.config.facilities.is_some(),
                "Facility inventory in Analysis Results → Assumptions".into(),
            ));
        }

        if kind.needs_pair() {
            requirements.push(Requirement::new(
                selected == 2,
                format!("Exactly two nodes selected on the map, as source and destination ({selected} selected)"),
            ));
        } else if kind.needs_single_node() {
            requirements.push(Requirement::new(
                selected == 1,
                format!("Exactly one node selected on the map ({selected} selected)"),
            ));
        } else if kind == AnalysisKindUi::RankCandidates {
            requirements.push(Requirement::new(
                selected > 0,
                format!(
                    "One or more nodes selected to treat as candidate sites ({selected} selected)"
                ),
            ));
        }

        if kind.needs_coverage() {
            let outage = kind == AnalysisKindUi::GroupOutage;
            if outage {
                requirements.push(Requirement::new(
                    self.analysis.outage.ready(self.analysis_fingerprint(live)),
                    "Preview and select 1 to 64 active dependencies in Analysis Results.".into(),
                ));
            }
            let has_coverage = self.service_input_at(live).is_some_and(|run| {
                run.source.nodes.len() == enabled_nodes
                    && (outage || run.source.outcome.unavailable_paths == 0)
                    && run
                        .source
                        .nodes
                        .iter()
                        .all(|n| self.mesh.get_node(n.id).is_some_and(participant))
            });
            requirements.push(Requirement::optional(
                self.population_manager.has_loaded_data(),
                "Loaded population data (the worker checks study area coverage)".into(),
            ));
            // Shared outages use a fixed full study. Legacy analyses also support topology alone.
            let coverage_requirement = if outage {
                Requirement::new
            } else {
                Requirement::optional
            };
            requirements.push(coverage_requirement(
                has_coverage,
                "Completed two-way coverage for all enabled radios. Use Analysis Results → Solve together. The worker checks inputs and paths."
                    .to_string(),
            ));
        }

        requirements
    }

    /// Why a command cannot run right now, if it cannot.
    pub(super) fn analysis_blocker(&self, kind: AnalysisKindUi) -> Option<String> {
        let Some(live) = self.ready_service_data() else {
            return Some(CHECKING_CROPS.into());
        };
        self.analysis_blocker_at(kind, live)
    }

    pub(super) fn analysis_blocker_at(
        &self,
        kind: AnalysisKindUi,
        live: [u64; 4],
    ) -> Option<String> {
        self.analysis_requirements_at(kind, live)
            .into_iter()
            .find(|requirement| requirement.blocking())
            .map(|requirement| requirement.text)
    }
}
