//! Per-node totals from a completed RF coverage run, independent of map styling.

use std::fmt::Write as _;
use std::sync::Arc;

use crate::analysis::jobs::CancellationToken;
use crate::app::coverage_stats::{cell_area_km2, people};
use crate::app::coverage_workspace::{
    append_coverage_test_radio_summary, coverage_test_radio_height, coverage_test_radio_rf_fields,
};
use crate::app::units::UnitSystem;
use crate::coverage_run::CoverageRun;
use crate::jobs::{CoverageMergeMode, CoverageMode, CoverageNodeSummary, CoverageOutcome, HexCell};

pub(super) mod map;
use map::{ReportBasemap, ReportMap};

pub(crate) struct CoverageReportSource {
    pub(crate) version: u64,
    pub(super) nodes: Arc<[CoverageNodeSummary]>,
    // In contributor order, matching the per-node margins.
    positions: Vec<Option<walkers::Position>>,
    mode: CoverageMode,
    minimum_margin_db: f64,
    frequency_mhz: f64,
    pub(super) grid_resolution_m: f64,
    use_per_node_margins: bool,
    pub(super) facts: CoverageRunFacts,
    pub(super) outcome: CoverageOutcome,
    pub(super) duration_ms: Option<u64>,
}

pub(super) struct CoverageRunFacts {
    pub(super) all_sites: bool,
    pub(super) merge_mode: CoverageMergeMode,
    pub(super) colors: crate::coverage_bands::CoverageColorScale,
    pub(super) cutoff_db: f64,
    propagation_model: &'static str,
    algorithm: &'static str,
    backend: &'static str,
    clutter: &'static str,
    test_radio_label: &'static str,
    test_radio_rf: Vec<(&'static str, String)>,
    test_radio_height: String,
}

pub(super) struct ReportSettings {
    pub(super) heading: &'static str,
    pub(super) fields: Vec<(&'static str, String)>,
}

impl CoverageRunFacts {
    fn append_solver_and_test_radio(&self, description: &mut String) {
        let _ = write!(
            description,
            " · {} · {} · {} · Land-cover clutter {} · {} · ",
            self.propagation_model,
            self.algorithm,
            self.backend,
            self.clutter.to_ascii_lowercase(),
            self.test_radio_label,
        );
        append_coverage_test_radio_summary(
            description,
            self.test_radio_rf
                .iter()
                .map(|(label, value)| (*label, value)),
            &self.test_radio_height,
        );
    }
}

/// Provenance shared by consumers of a completed RF run, independent of its display overlay.
pub(super) struct CoverageRunMetadata {
    pub(super) version: u64,
    pub(super) mode: CoverageMode,
    pub(super) merge: CoverageMergeMode,
    pub(super) contributors: Arc<[CoverageNodeSummary]>,
    pub(super) grid_resolution_m: f64,
    pub(super) outcome: CoverageOutcome,
    pub(super) description: String,
    pub(super) direction_label: &'static str,
    pub(super) colors: crate::coverage_bands::CoverageColorScale,
}

impl CoverageRunMetadata {
    /// Worker-only translation. Contributor order belongs to the retained margins.
    pub(super) fn service_source(&self) -> crate::analysis::evidence::CoverageSource {
        crate::analysis::evidence::CoverageSource {
            version: self.version,
            mode: self.mode,
            merge: self.merge,
            contributors: self.contributors.iter().map(|radio| radio.id).collect(),
            radius_m: self.grid_resolution_m,
            outcome: self.outcome,
        }
    }
}

impl CoverageReportSource {
    pub(super) fn from_run(run: &CoverageRun, all_sites: bool, custom_radio: bool) -> Self {
        let retains_margins = run.merge_mode != CoverageMergeMode::MaxFadeMargin;
        let coverage_cutoff = if retains_margins {
            run.best_unit_threshold
        } else {
            run.snr_threshold
        };
        Self {
            version: run.version,
            nodes: run
                .nodes
                .iter()
                .map(|node| CoverageNodeSummary {
                    id: node.id,
                    name: node.name.clone(),
                })
                .collect(),
            positions: run
                .nodes
                .iter()
                .map(|node| {
                    (node.lat.abs() <= 90.0 && node.lon.is_finite()).then(|| {
                        walkers::Position::new(super::ui::normalize_lon(node.lon), node.lat)
                    })
                })
                .collect(),
            mode: run.mode,
            minimum_margin_db: run.snr_marginal.max(coverage_cutoff),
            frequency_mhz: run.frequency_mhz,
            grid_resolution_m: run.hex_resolution_m,
            use_per_node_margins: retains_margins || run.mode == CoverageMode::TwoWayCoverage,
            facts: CoverageRunFacts {
                all_sites,
                merge_mode: run.merge_mode,
                colors: crate::coverage_bands::CoverageColorScale {
                    good: run.snr_good,
                    fair: run.snr_fair,
                    marginal: run.snr_marginal,
                    smooth: run.smooth_coverage_colors,
                },
                cutoff_db: coverage_cutoff,
                propagation_model: run.propagation.model.coverage_model().label(),
                algorithm: run.algorithm.label(),
                backend: run.backend(false).label(),
                clutter: if run.land_cover_config.enabled {
                    "On"
                } else {
                    "Off"
                },
                test_radio_label: if custom_radio {
                    "Custom test radio"
                } else {
                    "Default test radio"
                },
                test_radio_rf: coverage_test_radio_rf_fields(&run.test_node, run.mode)
                    .into_iter()
                    .flatten()
                    .collect(),
                test_radio_height: coverage_test_radio_height(
                    &run.test_node,
                    &format!("{:.2} m", run.test_node.antenna_height_agl),
                ),
            },
            outcome: CoverageOutcome::default(),
            duration_ms: None,
        }
    }

    /// Keep the actual radio order, including for cached refreshes. For
    /// selection-scoped runs the normal command adds comparison radios on
    /// entering Unique and drops them again on exit.
    pub(super) fn comparison_contributors(
        &self,
        mesh: &crate::graph::routing::MeshNetwork,
        merge: CoverageMergeMode,
        selection: &std::collections::HashSet<crate::graph::models::NodeId>,
    ) -> Option<(Vec<crate::graph::models::ResolvedNodeProfile>, bool)> {
        if self.mode != CoverageMode::TwoWayCoverage || self.nodes.is_empty() {
            return None;
        }
        if !self.facts.all_sites && self.facts.merge_mode == CoverageMergeMode::UniqueCoverage {
            return None;
        }
        if merge == CoverageMergeMode::UniqueCoverage
            && (!self.facts.all_sites
                || selection.len() != 1
                || !self.nodes.iter().any(|node| selection.contains(&node.id)))
        {
            return None;
        }
        let nodes = self
            .nodes
            .iter()
            .map(|radio| {
                let node = mesh.get_node(radio.id)?;
                if !super::coverage_workspace::coverage_radio_is_eligible(node) {
                    return None;
                }
                mesh.resolve_node(radio.id)
            })
            .collect::<Option<Vec<_>>>()?;
        Some((nodes, self.facts.all_sites))
    }

    pub(super) fn supports_report(&self) -> bool {
        self.use_per_node_margins || self.nodes.len() == 1
    }

    pub(super) fn records_owners(&self) -> bool {
        self.use_per_node_margins && self.outcome.visible_cells > 0
    }

    pub(crate) fn scope(&self) -> &'static str {
        if self.facts.all_sites {
            "All eligible network radios"
        } else if self.facts.merge_mode == CoverageMergeMode::UniqueCoverage {
            "One selected radio compared with the network"
        } else {
            "Selected radios"
        }
    }

    pub(super) fn summary(&self) -> String {
        let radio = if self.nodes.len() == 1 {
            "radio"
        } else {
            "radios"
        };
        format!(
            "Run {} · {} · {} {radio} evaluated",
            self.version,
            self.scope(),
            self.nodes.len(),
        )
    }

    pub(super) fn ranking_criteria(&self) -> String {
        format!(
            "{} at {} MHz. Rankings count cells with at least {} dB of fade margin.",
            coverage_direction(self.mode),
            self.frequency_mhz,
            self.minimum_margin_db,
        )
    }

    pub(super) fn description(&self) -> String {
        let direction = coverage_direction(self.mode);
        let mut description = format!(
            "{} · Run {} · {} radios evaluated · {direction} · {} MHz · {:.0} m cell radius · Coverage cutoff {} dB · Rankings use ≥ {} dB",
            self.scope(),
            self.version,
            self.nodes.len(),
            self.frequency_mhz,
            self.grid_resolution_m,
            self.facts.cutoff_db,
            self.minimum_margin_db,
        );
        self.facts.append_solver_and_test_radio(&mut description);
        for notice in self.run_notices() {
            let _ = write!(description, " · {notice}");
        }
        description
    }

    fn settings(&self) -> [ReportSettings; 3] {
        let mut test_radio = self.facts.test_radio_rf.clone();
        test_radio.push(("Antenna height", self.facts.test_radio_height.clone()));
        [
            ReportSettings {
                heading: "Coverage grid",
                fields: vec![
                    ("Cell radius", format!("{:.0} m", self.grid_resolution_m)),
                    ("Coverage cutoff", format!("{} dB", self.facts.cutoff_db)),
                ],
            },
            ReportSettings {
                heading: "Propagation",
                fields: vec![
                    ("Model", self.facts.propagation_model.into()),
                    ("Algorithm", self.facts.algorithm.into()),
                    ("Backend", self.facts.backend.into()),
                    ("Land-cover clutter", self.facts.clutter.into()),
                ],
            },
            ReportSettings {
                heading: self.facts.test_radio_label,
                fields: test_radio,
            },
        ]
    }

    pub(super) fn run_notices(&self) -> Vec<String> {
        let mut notices = Vec::new();
        if self.outcome.unavailable_paths > 0 {
            notices.push(format!(
                "Missing terrain for {} path evaluations.",
                self.outcome.unavailable_paths
            ));
        }
        if self.outcome.surface_fallback_radios > 0 {
            notices.push(format!(
                "Measured surface unavailable for {} radios.",
                self.outcome.surface_fallback_radios
            ));
        }
        if self.outcome.modeled_obstruction_paths > 0
            || self.outcome.modeled_obstruction_missing_paths > 0
            || self.outcome.glo_surface_suppressed_paths > 0
        {
            notices.push(format!(
                "Modeled global obstruction was sampled in {} profile evaluations and unavailable in {}. Extra clutter was suppressed over GLO in {} evaluations.",
                self.outcome.modeled_obstruction_paths,
                self.outcome.modeled_obstruction_missing_paths,
                self.outcome.glo_surface_suppressed_paths
            ));
        }
        notices
    }

    pub(super) fn run_metadata(&self) -> CoverageRunMetadata {
        let direction = coverage_direction(self.mode);
        let merge = match self.facts.merge_mode {
            CoverageMergeMode::MaxFadeMargin => "Strongest fade margin",
            CoverageMergeMode::BestUnit => "Best serving site",
            CoverageMergeMode::Redundancy => "Redundancy",
            CoverageMergeMode::UniqueCoverage => "Unique coverage",
        };
        let mut description = format!(
            "{} · {} radios evaluated · {direction} · {merge} · {} MHz · {:.0} m cell radius · Coverage cutoff {} dB",
            self.scope(),
            self.nodes.len(),
            self.frequency_mhz,
            self.grid_resolution_m,
            self.facts.cutoff_db,
        );
        self.facts.append_solver_and_test_radio(&mut description);
        CoverageRunMetadata {
            version: self.version,
            mode: self.mode,
            merge: self.facts.merge_mode,
            contributors: Arc::clone(&self.nodes),
            grid_resolution_m: self.grid_resolution_m,
            outcome: self.outcome,
            colors: self.facts.colors,
            direction_label: direction,
            description,
        }
    }
}

fn coverage_direction(mode: CoverageMode) -> &'static str {
    match mode {
        CoverageMode::TxCoverage => "Downlink (TX)",
        CoverageMode::RxCoverage => "Uplink (RX)",
        CoverageMode::TwoWayCoverage => "Two-way",
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Ranking {
    #[default]
    Population,
    Area,
}

impl Ranking {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Population => "People covered",
            Self::Area => "Area covered",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Population => "Which nodes cover the most people?",
            Self::Area => "Which nodes cover the most area?",
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct ReportHeadings {
    pub(super) title: String,
    pub(super) columns: [String; 4],
}

impl ReportHeadings {
    pub(super) const DEFAULT_COLUMNS: [&str; 4] =
        ["Rank", "Node", "Covered area", "Estimated people"];

    pub(super) fn title(&self, ranking: Ranking) -> &str {
        nonempty_or(&self.title, ranking.title())
    }

    pub(super) fn columns(&self) -> [&str; 4] {
        std::array::from_fn(|index| nonempty_or(&self.columns[index], Self::DEFAULT_COLUMNS[index]))
    }
}

fn nonempty_or<'a>(text: &'a str, default: &'a str) -> &'a str {
    let text = text.trim();
    if text.is_empty() { default } else { text }
}

pub(super) struct CoverageReportRow {
    node: CoverageNodeSummary,
    position: Option<walkers::Position>,
    area_km2: f64,
    estimated_people: f64,
    sampled_cells: usize,
    missing_samples: usize,
}

impl CoverageReportRow {
    pub(super) fn node_id(&self) -> crate::graph::models::NodeId {
        self.node.id
    }

    fn maps_url(&self) -> Option<String> {
        self.position.map(super::ui::google_maps_url)
    }

    fn population(&self) -> Option<f64> {
        (self.sampled_cells > 0 || self.missing_samples == 0).then_some(self.estimated_people)
    }

    fn population_is_partial(&self) -> bool {
        self.sampled_cells > 0 && self.missing_samples > 0
    }

    pub(super) fn display(&self, index: usize, ranking: Ranking, units: UnitSystem) -> [String; 4] {
        let population = self.population();
        let rank = if ranking == Ranking::Population && population.is_none() {
            "—".to_owned()
        } else {
            (index + 1).to_string()
        };
        let population = match population {
            Some(value) if self.population_is_partial() => format!("{} (partial)", people(value)),
            Some(value) => people(value),
            None => "Unavailable".to_owned(),
        };
        [
            rank,
            self.node.name.clone(),
            units.area(self.area_km2),
            population,
        ]
    }
}

pub(super) struct CoverageReport {
    pub(super) summary: String,
    pub(super) ranking_criteria: String,
    pub(super) settings: [ReportSettings; 3],
    run_notices: Vec<String>,
    rows: Vec<CoverageReportRow>,
    area_order: Vec<usize>,
    population_order: Vec<usize>,
    has_unavailable_cells: bool,
    has_missing_population: bool,
}

impl CoverageReport {
    pub(super) const METHODOLOGY: &str = "Each node gets credit for its full modeled footprint, including shared cells. Area includes water. Terrain gaps can reduce modeled coverage. Population estimates use loaded WorldPop 2020 rasters.";

    pub(super) fn build(
        source: &CoverageReportSource,
        cells: &[HexCell],
        mut population_density: impl FnMut(f64, f64) -> Option<f64>,
        cancel: &CancellationToken,
    ) -> Option<Self> {
        let mut rows: Vec<_> = source
            .nodes
            .iter()
            .cloned()
            .zip(source.positions.iter().copied())
            .map(|(node, position)| CoverageReportRow {
                node,
                position,
                area_km2: 0.0,
                estimated_people: 0.0,
                sampled_cells: 0,
                missing_samples: 0,
            })
            .collect();
        let mut sampled_cells = Vec::with_capacity(cells.len());
        let mut has_unavailable_cells = false;
        for cell in cells {
            if cancel.is_canceled() {
                return None;
            }
            if cell.unavailable_offline {
                has_unavailable_cells = true;
                continue;
            }
            sampled_cells.push((cell, cell.center()));
        }
        // One-way coverage cells are assembled from a hash map. Walk nearby cells
        // together so a wide report can reuse WorldPop's decoded raster blocks.
        sampled_cells.sort_unstable_by_key(|&(_, (lat, lon))| {
            ((lat * 4.0).floor() as i32, (lon * 4.0).floor() as i32)
        });
        for (cell, (lat, lon)) in sampled_cells {
            if cancel.is_canceled() {
                return None;
            }
            let area_km2 = cell_area_km2(cell);
            if !area_km2.is_finite() || area_km2 <= 0.0 {
                continue;
            }

            // Every qualifying node uses the same cell sample. Read it once, only if needed.
            let mut sampled_population = None;
            let mut tally = |node_index: usize, margin_db: f64| {
                if !margin_db.is_finite() || margin_db < source.minimum_margin_db {
                    return;
                }
                let Some(row) = rows.get_mut(node_index) else {
                    return;
                };
                row.area_km2 += area_km2;
                let population = sampled_population.get_or_insert_with(|| {
                    population_density(lat, lon).map(|density| density * area_km2)
                });
                if let Some(population) = population {
                    row.estimated_people += *population;
                    row.sampled_cells += 1;
                } else {
                    row.missing_samples += 1;
                }
            };
            if source.use_per_node_margins {
                if let Some(details) = &cell.best_unit {
                    for margin in &details.margins {
                        tally(margin.node_index as usize, f64::from(margin.fade_margin_db));
                    }
                }
            } else {
                tally(0, cell.snr_db);
            }
        }
        if cancel.is_canceled() {
            return None;
        }

        let tie_break = |left: &CoverageReportRow, right: &CoverageReportRow| {
            left.node
                .name
                .cmp(&right.node.name)
                .then(left.node.id.cmp(&right.node.id))
        };
        let mut area_order: Vec<_> = (0..rows.len()).collect();
        let mut population_order = area_order.clone();
        area_order.sort_unstable_by(|&a, &b| {
            rows[b]
                .area_km2
                .total_cmp(&rows[a].area_km2)
                .then_with(|| tie_break(&rows[a], &rows[b]))
        });
        population_order.sort_unstable_by(|&a, &b| {
            let a_value = rows[a].population().unwrap_or(-1.0);
            let b_value = rows[b].population().unwrap_or(-1.0);
            b_value
                .total_cmp(&a_value)
                .then_with(|| tie_break(&rows[a], &rows[b]))
        });
        Some(Self {
            summary: source.summary(),
            ranking_criteria: source.ranking_criteria(),
            settings: source.settings(),
            run_notices: source.run_notices(),
            area_order,
            population_order,
            has_unavailable_cells,
            has_missing_population: rows.iter().any(|row| row.missing_samples > 0),
            rows,
        })
    }

    pub(super) fn rows(
        &self,
        ranking: Ranking,
    ) -> impl ExactSizeIterator<Item = &CoverageReportRow> {
        let order = match ranking {
            Ranking::Area => &self.area_order,
            Ranking::Population => &self.population_order,
        };
        order.iter().map(|&index| &self.rows[index])
    }

    pub(super) fn notices(&self) -> impl Iterator<Item = &str> {
        self.run_notices.iter().map(String::as_str).chain([
            self.has_unavailable_cells.then_some(
                "Cells without a usable path estimate were excluded.",
            ),
            self.has_missing_population.then_some(
                "Population data is missing in some covered cells. Partial estimates use available samples and their ranks may change. Unavailable rows have no population rank.",
            ),
        ]
        .into_iter()
        .flatten())
    }

    pub(super) fn html(
        &self,
        headings: &ReportHeadings,
        ranking: Ranking,
        units: UnitSystem,
        retained: bool,
        basemap: ReportBasemap,
    ) -> Result<String, String> {
        let title = escape_html(headings.title(ranking));
        let mut html = format!(
            "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\n\
            <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
            <title>{title}</title>\n\
            <style>body{{font:16px system-ui,sans-serif;color:#17242d;margin:2.5rem auto;padding:0 1rem;max-width:58rem}}\
            h1{{line-height:1.15}}table{{width:100%;border-collapse:collapse}}\
            td,th{{padding:.55rem .75rem;text-align:left;border-bottom:1px solid #ccd5db;overflow-wrap:anywhere}}\
            th{{background:#edf3f6}}tr{{break-inside:avoid}}td{{font-variant-numeric:tabular-nums}}\
            .run-summary{{color:#455862}}.criteria{{font-weight:600}}\
            .locations{{margin:1.25rem 0;break-inside:avoid}}\
            .locations img{{display:block;max-width:100%;height:auto;border:1px solid #ccd5db}}\
            .locations figcaption{{font-size:.875rem;color:#455862;margin-top:.4rem}}\
            .map-link{{white-space:nowrap}}\
            .settings{{display:grid;grid-template-columns:repeat(auto-fit,minmax(min(100%,16rem),1fr));gap:1rem}}\
            .settings section{{border-top:1px solid #ccd5db;break-inside:avoid}}\
            .settings h3{{font-size:1rem;margin:.75rem 0 .5rem}}\
            .settings dl{{display:grid;grid-template-columns:max-content minmax(0,1fr);gap:.2rem .65rem;margin:0;font-size:.875rem}}\
            .settings dt{{color:#455862}}.settings dd{{margin:0;overflow-wrap:anywhere}}\
            @media print{{body{{margin:0;padding:0}}}}</style></head><body>\n\
            <h1>{title}</h1>\n<p>Ranked by {}</p>\n<p class=\"run-summary\">{}</p>\n<p class=\"criteria\">{}</p>\n",
            ranking.label().to_lowercase(),
            escape_html(&self.summary),
            escape_html(&self.ranking_criteria),
        );
        if retained {
            html.push_str("<p>Saved from an earlier coverage calculation.</p>\n");
        }
        for notice in self.notices() {
            let _ = writeln!(html, "<p>{}</p>", escape_html(notice));
        }
        html.push_str("<table><thead><tr>");
        for label in headings.columns() {
            let _ = write!(html, "<th scope=\"col\">{}</th>", escape_html(label));
        }
        html.push_str("<th scope=\"col\">Map</th></tr></thead><tbody>\n");
        for (index, row) in self.rows(ranking).enumerate() {
            html.push_str("<tr>");
            for value in row.display(index, ranking, units) {
                let _ = write!(html, "<td>{}</td>", escape_html(&value));
            }
            if let Some(url) = row.maps_url() {
                let _ = write!(
                    html,
                    "<td><a class=\"map-link\" href=\"{}\" target=\"_blank\" rel=\"noopener noreferrer\" title=\"Open this radio in Google Maps\">[map]</a></td>",
                    escape_html(&url)
                );
            } else {
                html.push_str("<td>—</td>");
            }
            html.push_str("</tr>\n");
        }
        html.push_str("</tbody></table>\n");
        let positions = self.rows.iter().filter_map(|row| row.position);
        if let Some(map) = ReportMap::render(positions, basemap, &CancellationToken::default()) {
            let _ = writeln!(
                html,
                "<figure class=\"locations\"><img src=\"{}\" width=\"{}\" height=\"{}\" alt=\"Radio locations for this coverage run\">",
                map.png_data_uri()?,
                map.image.width(),
                map.image.height(),
            );
            if map.credit.is_some() || map.note.is_some() {
                html.push_str("<figcaption>");
                if let Some(credit) = &map.credit {
                    let _ = write!(
                        html,
                        "<a href=\"{}\">{}</a>",
                        escape_html(credit.url),
                        escape_html(credit.text),
                    );
                }
                if let Some(note) = map.note {
                    let _ = write!(html, "<div>{}</div>", escape_html(note));
                }
                html.push_str("</figcaption>\n");
            }
            html.push_str("</figure>\n");
        }
        let _ = writeln!(html, "<p>{}</p>", Self::METHODOLOGY);
        html.push_str("<h2>Run settings</h2>\n<div class=\"settings\">\n");
        for group in &self.settings {
            let _ = writeln!(html, "<section><h3>{}</h3><dl>", escape_html(group.heading));
            for (label, value) in &group.fields {
                let _ = writeln!(
                    html,
                    "<dt>{}</dt><dd>{}</dd>",
                    escape_html(label),
                    escape_html(value)
                );
            }
            html.push_str("</dl></section>\n");
        }
        html.push_str("</div>\n");
        html.push_str("</body></html>\n");
        Ok(html)
    }
}

fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

#[cfg(test)]
mod tests;
