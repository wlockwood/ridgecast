//! Population and land-area totals printed onto an exported coverage image.
//!
//! The export can describe coverage two ways, and the user picks either or
//! both: a **stats card** totalling the whole exported run, and **per-site**
//! lines appended to each site's legend caption. Both come from the same tally,
//! so a card and a callout can never disagree about the same ground.
//!
//! Two things are deliberately kept apart here:
//!
//! * **Land area** is always available — it is geometry, summed from evaluated
//!   cells with usable terrain, including Poor cells and hidden fills.
//! * **Population** needs a WorldPop raster to be loaded. When there is none,
//!   the figure is `None` and the line is left out, never printed as `0`. A
//!   confident "0 people" over a city is worse than saying nothing, and the
//!   same distinction is already load-bearing in `analysis::service`.
//!
//! Per-site figures need to know which node won each cell, which only the
//! owner-aware merge modes record ([`cell_owner`]). The dialog disables the
//! per-site option in the other modes rather than printing blanks.
//!
//! Summing population walks every cell against every loaded raster, so none of
//! this runs on the UI thread: the export's render thread calls it while it
//! already has the cells in hand.

use crate::app::units::UnitSystem;
use crate::coverage_bands::{SignalBand, signal_band};
use crate::engine::population::PopulationManager;
use crate::graph::models::NodeId;
use crate::jobs::HexCell;

/// The cut points a cell is banded against, carried as one value because the
/// three are meaningless apart and easy to pass in the wrong order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BandThresholds {
    pub good: f64,
    pub fair: f64,
    pub marginal: f64,
}

/// How much breakdown a stats block carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum StatsDetail {
    /// Land area and population, one line each.
    #[default]
    Totals,
    /// The totals, each with its ratio to the free-space or network footprint.
    TotalsWithShare,
    /// One line per signal band, plus the total.
    PerBand,
}

impl StatsDetail {
    pub(crate) const ALL: [Self; 3] = [Self::Totals, Self::TotalsWithShare, Self::PerBand];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Totals => "Totals only",
            Self::TotalsWithShare => "Totals with ratios",
            Self::PerBand => "Per band",
        }
    }

    pub(crate) const fn hover(self) -> &'static str {
        match self {
            Self::Totals => {
                "Show the area and population evaluated, including Poor cells and hidden fills."
            }
            Self::TotalsWithShare => {
                "Show totals and ratios. Whole-run ratios compare all evaluated cells with those that would clear Marginal without terrain or clutter. They can exceed 100%. Site ratios show each site's share of the evaluated totals."
            }
            Self::PerBand => {
                "Show area and population by coverage band, plus totals. Includes hidden fills and makes the card taller."
            }
        }
    }
}

/// Land area and population for one set of cells.
///
/// `population` is `None` when no raster was loaded, which is not the same as
/// nobody living there.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Tally {
    pub area_km2: f64,
    pub population: Option<f64>,
}

/// A coverage run's evaluated area and population, split into signal bands
/// and totalled, with the free-space footprint used as a comparison baseline.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct CoverageTally {
    /// Indexed by [`SignalBand::ALL`]. Bands are exclusive, so these sum to
    /// `total` for every cell that fell in a band.
    pub bands: [Tally; 4],
    pub total: Tally,
    /// Cells above Marginal under free-space path loss within the sites' ranges.
    /// The denominator [`StatsDetail::TotalsWithShare`] reports against.
    pub free_space: Tally,
}

/// Ground area of one cell, in square kilometers.
///
/// An equirectangular shoelace over the cell's own polygon rather than a
/// nominal figure derived from the hex resolution: cells at the top and bottom
/// of a tall export cover measurably different ground, and the polygon is the
/// only thing that knows it.
pub(crate) fn cell_area_km2(cell: &HexCell) -> f64 {
    if cell.polygon.len() < 3 {
        return 0.0;
    }
    let mean_lat =
        cell.polygon.iter().map(|point| point.0).sum::<f64>() / cell.polygon.len() as f64;
    let lon_scale = 111_320.0 * mean_lat.to_radians().cos();
    let lat_scale = 111_320.0;
    let origin = cell.polygon[0];
    let mut twice_area = 0.0;
    for index in 0..cell.polygon.len() {
        let a = cell.polygon[index];
        let b = cell.polygon[(index + 1) % cell.polygon.len()];
        twice_area += (a.1 - origin.1) * lon_scale * (b.0 - origin.0) * lat_scale
            - (b.1 - origin.1) * lon_scale * (a.0 - origin.0) * lat_scale;
    }
    twice_area.abs() / 2.0 / 1_000_000.0
}

/// The node that wins a cell, or `None` when the run did not record ownership.
///
/// Only the owner-aware merge modes (Best Unit, Redundancy, Unique Coverage)
/// populate `best_unit`; Max Fade Margin keeps the strongest signal without
/// remembering whose it was. A caller that needs per-site figures has to cope
/// with every cell answering `None`.
pub(crate) fn cell_owner(cell: &HexCell) -> Option<NodeId> {
    let best_unit = cell.best_unit.as_ref()?;
    best_unit
        .nodes
        .get(best_unit.winner_index as usize)
        .map(|node| node.id)
}

/// Whether any cell records an owner, and so whether per-site figures are
/// available for this run at all.
#[cfg(test)]
fn records_cell_owners(cells: &[HexCell]) -> bool {
    cells.iter().any(|cell| cell_owner(cell).is_some())
}

/// A cell that contributes to a tally.
///
/// An empty polygon has no area to add, and a cell whose terrain was missing
/// offline carries no signal estimate, so counting it would inflate the
/// evaluated footprint with ground nothing was actually computed for. Poor
/// signal and hidden fill do not exclude an otherwise evaluated cell.
fn cell_counts(cell: &HexCell) -> bool {
    !cell.polygon.is_empty() && !cell.unavailable_offline
}

/// Sums area and population over the cells that pass `keep`, split by band.
///
/// `free_space_centers` are cell centers with no polygons, so their area is
/// taken as the mean area of the cells that were counted. That keeps the share
/// in [`StatsDetail::TotalsWithShare`] a ratio of like to like; with nothing
/// counted there is no footprint to compare against and the area is zero.
#[cfg(test)]
pub(crate) fn tally(
    cells: &[HexCell],
    keep: impl Fn(&HexCell) -> bool,
    free_space_centers: &[(f64, f64)],
    thresholds: BandThresholds,
    population: Option<&PopulationManager>,
    hex_res_m: f64,
) -> CoverageTally {
    tally_cancellable(
        cells,
        keep,
        free_space_centers,
        thresholds,
        population,
        hex_res_m,
        None,
    )
}

/// Like `tally`, but stops early when `control` is canceled, returning the partial sums so far.
/// Population sums are chunked (1024 centers) so cancellation is checked between raster passes.
/// `hex_res_m` is the cell resolution passed to the population sampler, in meters.
pub(crate) fn tally_cancellable(
    cells: &[HexCell],
    keep: impl Fn(&HexCell) -> bool,
    free_space_centers: &[(f64, f64)],
    thresholds: BandThresholds,
    population: Option<&PopulationManager>,
    hex_res_m: f64,
    control: Option<&crate::export_job::ExportControl>,
) -> CoverageTally {
    tally_from_cells_cancellable(
        cells.iter(),
        keep,
        free_space_centers,
        thresholds,
        population,
        hex_res_m,
        control,
    )
}

/// The same tally over ordered borrowed cells, without copying their polygons.
pub(crate) fn tally_from_cells_cancellable<'a>(
    cells: impl IntoIterator<Item = &'a HexCell>,
    keep: impl Fn(&HexCell) -> bool,
    free_space_centers: &[(f64, f64)],
    thresholds: BandThresholds,
    population: Option<&PopulationManager>,
    hex_res_m: f64,
    control: Option<&crate::export_job::ExportControl>,
) -> CoverageTally {
    let mut band_centers: [Vec<(f64, f64)>; 4] = Default::default();
    let mut band_area = [0.0f64; 4];
    let mut all_centers = Vec::new();
    let mut total_area = 0.0;
    let mut counted = 0usize;

    for cell in cells
        .into_iter()
        .inspect(|_| {
            #[cfg(test)]
            super::coverage_export::partition_tests::record_tally_visit();
        })
        .filter(|cell| cell_counts(cell) && keep(cell))
    {
        if control.is_some_and(|job| job.canceled()) {
            break;
        }
        let center = cell.center();
        let area = cell_area_km2(cell);
        all_centers.push(center);
        total_area += area;
        counted += 1;
        let index = band_index(signal_band(
            cell.snr_db,
            thresholds.good,
            thresholds.fair,
            thresholds.marginal,
        ));
        band_centers[index].push(center);
        band_area[index] += area;
    }

    let sum = |centers: &[(f64, f64)]| {
        population.map(|manager| {
            if control.is_none() {
                return manager.sum_population_from_centers_with_resolution(centers, hex_res_m);
            }
            let mut total = 0.0;
            for chunk in centers.chunks(1024) {
                if control.is_some_and(|job| job.canceled()) {
                    break;
                }
                total += manager.sum_population_from_centers_with_resolution(chunk, hex_res_m);
            }
            total
        })
    };

    let mean_cell_area = if counted > 0 {
        total_area / counted as f64
    } else {
        0.0
    };

    CoverageTally {
        bands: std::array::from_fn(|index| Tally {
            area_km2: band_area[index],
            population: sum(&band_centers[index]),
        }),
        total: Tally {
            area_km2: total_area,
            population: sum(&all_centers),
        },
        free_space: Tally {
            area_km2: free_space_centers.len() as f64 * mean_cell_area,
            population: sum(free_space_centers),
        },
    }
}

/// Position of `band` in [`CoverageTally::bands`] (the order of [`SignalBand::ALL`]).
const fn band_index(band: SignalBand) -> usize {
    match band {
        SignalBand::Good => 0,
        SignalBand::Fair => 1,
        SignalBand::Marginal => 2,
        SignalBand::Poor => 3,
    }
}

/// Rounds a population estimate to whole people, grouped in thousands.
///
/// The raster is people-per-pixel scaled by area, so the fractional part is an
/// artifact of the scaling rather than a real half-person.
pub(super) fn people(count: f64) -> String {
    let rounded = count.round().max(0.0) as u64;
    let digits = rounded.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// `value` as a percentage of `whole`, or `None` where that would divide by
/// zero — an empty footprint has no share to report, which is not 0%.
fn share(value: f64, whole: f64) -> Option<f64> {
    (whole > 0.0).then(|| value / whole * 100.0)
}

/// What a percentage in [`StatsDetail::TotalsWithShare`] is measured against.
///
/// A whole run's evaluated footprint, including Poor cells, is compared with
/// the free-space cells above Marginal. This ratio can exceed 100% for both
/// area and population. The free-space footprint is deduplicated across every
/// node, so a site's winning cells are compared with the network's evaluated
/// footprint instead.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Basis {
    pub tally: Tally,
    /// Named in the line, as in "62% of free-space footprint".
    pub label: &'static str,
}

impl Basis {
    pub(crate) const FREE_SPACE: &'static str = "free-space footprint";
    pub(crate) const NETWORK: &'static str = "network footprint";
}

impl CoverageTally {
    /// The caption lines for this tally, at the requested level of detail.
    ///
    /// No heading: the caller decides whether these lines sit under a site's
    /// name or under a card title of their own. A `basis` of `None` prints the
    /// totals bare even at [`StatsDetail::TotalsWithShare`], since a share of
    /// an unknown whole is not a number worth inventing.
    pub(crate) fn lines(
        &self,
        detail: StatsDetail,
        units: UnitSystem,
        basis: Option<Basis>,
    ) -> Vec<String> {
        match detail {
            StatsDetail::Totals => self.total_lines(units, None),
            StatsDetail::TotalsWithShare => self.total_lines(units, basis),
            StatsDetail::PerBand => {
                let mut lines: Vec<String> = SignalBand::ALL
                    .into_iter()
                    .map(|band| {
                        let tally = self.bands[band_index(band)];
                        match tally.population {
                            Some(count) => format!(
                                "{}: {} / {}",
                                band.label(),
                                units.area(tally.area_km2),
                                people(count)
                            ),
                            None => format!("{}: {}", band.label(), units.area(tally.area_km2)),
                        }
                    })
                    .collect();
                lines.extend(self.total_lines(units, None));
                lines
            }
        }
    }

    fn total_lines(&self, units: UnitSystem, basis: Option<Basis>) -> Vec<String> {
        let area = units.area(self.total.area_km2);
        let mut lines = vec![match basis.and_then(|basis| {
            share(self.total.area_km2, basis.tally.area_km2).map(|p| (p, basis.label))
        }) {
            Some((percent, label)) => {
                format!("Evaluated footprint: {area} ({percent:.0}% of {label})")
            }
            None => format!("Evaluated footprint: {area}"),
        }];
        if let Some(count) = self.total.population {
            let people = people(count);
            lines.push(
                match basis.and_then(|basis| {
                    basis
                        .tally
                        .population
                        .and_then(|whole| share(count, whole))
                        .map(|p| (p, basis.label))
                }) {
                    Some((percent, label)) => {
                        format!("Evaluated population: {people} ({percent:.0}% of {label})")
                    }
                    None => format!("Evaluated population: {people}"),
                },
            );
        }
        lines
    }

    /// This tally as a denominator for another one.
    pub(crate) fn as_basis(&self, label: &'static str) -> Basis {
        Basis {
            tally: self.total,
            label,
        }
    }

    /// The free-space footprint as a denominator, for a whole run's card.
    pub(crate) fn free_space_basis(&self) -> Basis {
        Basis {
            tally: self.free_space,
            label: Basis::FREE_SPACE,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const THRESHOLDS: BandThresholds = BandThresholds {
        good: 20.0,
        fair: 10.0,
        marginal: 0.0,
    };

    /// A cell one kilometre on a side at the equator, so the expected areas are
    /// arithmetic a reader can check.
    fn square_cell(index: usize, snr_db: f64) -> HexCell {
        let side_deg = 1_000.0 / 111_320.0;
        let lat = index as f64 * side_deg;
        HexCell {
            polygon: vec![
                (lat, 0.0),
                (lat, side_deg),
                (lat + side_deg, side_deg),
                (lat + side_deg, 0.0),
            ],
            color_rgba: (0, 0, 0, 255),
            snr_db,
            unavailable_offline: false,
            best_unit: None,
        }
    }

    #[test]
    fn a_cell_area_is_the_ground_its_polygon_covers() {
        let area = cell_area_km2(&square_cell(0, 25.0));
        assert!((area - 1.0).abs() < 0.01, "expected ~1 km², got {area}");
    }

    #[test]
    fn a_degenerate_polygon_contributes_no_area() {
        let mut cell = square_cell(0, 25.0);
        cell.polygon.truncate(2);
        assert_eq!(cell_area_km2(&cell), 0.0);
    }

    /// Bands are exclusive, so the per-band areas have to add up to the total.
    /// A cell counted in two bands would overstate coverage in exactly the way
    /// a reader of the card could not detect.
    #[test]
    fn the_band_areas_sum_to_the_total() {
        let mut hidden_poor = square_cell(3, -5.0);
        hidden_poor.color_rgba.3 = 0;
        let cells = vec![
            square_cell(0, 25.0),
            square_cell(1, 15.0),
            square_cell(2, 5.0),
            hidden_poor,
        ];
        let tallied = tally(&cells, |_| true, &[], THRESHOLDS, None, 50.0);
        let banded: f64 = tallied.bands.iter().map(|band| band.area_km2).sum();
        assert!((banded - tallied.total.area_km2).abs() < 1e-9);
        assert!((tallied.total.area_km2 - 4.0).abs() < 0.05);
        assert!((tallied.bands[band_index(SignalBand::Poor)].area_km2 - 1.0).abs() < 0.05);
    }

    /// Ground nothing was computed for is not covered ground.
    #[test]
    fn offline_and_empty_cells_are_left_out() {
        let mut offline = square_cell(1, 25.0);
        offline.unavailable_offline = true;
        let mut empty = square_cell(2, 25.0);
        empty.polygon.clear();
        let cells = vec![square_cell(0, 25.0), offline, empty];
        let tallied = tally(&cells, |_| true, &[], THRESHOLDS, None, 50.0);
        assert!((tallied.total.area_km2 - 1.0).abs() < 0.05);
    }

    /// Without a raster the population line is absent rather than zero. A card
    /// reading "Evaluated population: 0" over a city is a worse answer than silence.
    #[test]
    fn a_missing_raster_omits_the_population_line_rather_than_printing_zero() {
        let cells = vec![square_cell(0, 25.0)];
        let tallied = tally(&cells, |_| true, &[], THRESHOLDS, None, 50.0);
        assert_eq!(tallied.total.population, None);
        let lines = tallied.lines(StatsDetail::Totals, UnitSystem::Metric, None);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("Evaluated footprint: "));
        assert!(!lines.iter().any(|line| line.contains("population")));
    }

    /// An empty free-space footprint has no share to report, so the totals are
    /// printed bare instead of claiming a percentage of nothing.
    #[test]
    fn a_share_of_an_empty_footprint_is_omitted() {
        let cells = vec![square_cell(0, 25.0)];
        let tallied = tally(&cells, |_| true, &[], THRESHOLDS, None, 50.0);
        let lines = tallied.lines(
            StatsDetail::TotalsWithShare,
            UnitSystem::Metric,
            Some(tallied.free_space_basis()),
        );
        assert!(!lines[0].contains('%'), "got {:?}", lines[0]);
    }

    /// Evaluated totals include Poor cells, while the free-space baseline only
    /// includes cells above Marginal. Area and population ratios can exceed
    /// 100%; an empty baseline must omit either ratio rather than divide by zero.
    #[test]
    fn evaluation_ratios_can_exceed_free_space_and_omit_zero_denominators() {
        let mut tallied = CoverageTally {
            total: Tally {
                area_km2: 2.0,
                population: Some(300.0),
            },
            free_space: Tally {
                area_km2: 1.0,
                population: Some(100.0),
            },
            ..Default::default()
        };
        let lines = tallied.lines(
            StatsDetail::TotalsWithShare,
            UnitSystem::Metric,
            Some(tallied.free_space_basis()),
        );
        assert!(lines[0].contains("200%"), "got {:?}", lines[0]);
        assert!(lines[1].contains("300%"), "got {:?}", lines[1]);

        tallied.free_space = Tally {
            area_km2: 0.0,
            population: Some(0.0),
        };
        let lines = tallied.lines(
            StatsDetail::TotalsWithShare,
            UnitSystem::Metric,
            Some(tallied.free_space_basis()),
        );
        assert!(
            lines.iter().all(|line| !line.contains('%')),
            "got {lines:?}"
        );
    }

    /// The free-space footprint is cell centers with no polygons, so its area
    /// is scaled from the mean area of the cells that were counted.
    #[test]
    fn the_free_space_area_scales_from_the_counted_cells() {
        let cells = vec![square_cell(0, 25.0), square_cell(1, 25.0)];
        let centers = vec![(0.0, 0.0), (0.1, 0.0), (0.2, 0.0), (0.3, 0.0)];
        let tallied = tally(&cells, |_| true, &centers, THRESHOLDS, None, 50.0);
        // Four free-space cells at ~1 km² each against two counted cells.
        assert!((tallied.free_space.area_km2 - 4.0).abs() < 0.1);
        let share = share(tallied.total.area_km2, tallied.free_space.area_km2)
            .expect("a non-empty footprint has a share");
        assert!((share - 50.0).abs() < 1.0, "got {share}");
    }

    #[test]
    fn per_band_detail_names_every_band_and_then_the_total() {
        let cells = vec![square_cell(0, 25.0), square_cell(1, 15.0)];
        let tallied = tally(&cells, |_| true, &[], THRESHOLDS, None, 50.0);
        let lines = tallied.lines(StatsDetail::PerBand, UnitSystem::Metric, None);
        assert_eq!(lines.len(), 5);
        for (line, band) in lines.iter().zip(SignalBand::ALL) {
            assert!(line.starts_with(band.label()), "got {line}");
        }
        assert!(lines[4].starts_with("Evaluated footprint: "));
    }

    /// `keep` is how per-site figures are taken, so it has to actually narrow
    /// the tally rather than only the band split.
    #[test]
    fn keep_narrows_the_tally_to_the_chosen_cells() {
        let cells = vec![square_cell(0, 25.0), square_cell(1, 25.0)];
        let first_only = tally(
            &cells,
            |cell| cell.center().0 < 0.005,
            &[],
            THRESHOLDS,
            None,
            50.0,
        );
        assert!((first_only.total.area_km2 - 1.0).abs() < 0.05);
    }

    /// The share names its denominator, because "62%" alone does not say what
    /// of. A card and a site card use different wholes and must say which.
    #[test]
    fn a_share_names_what_it_is_a_share_of() {
        let cells = vec![square_cell(0, 25.0), square_cell(1, 25.0)];
        let centers = vec![(0.0, 0.0), (0.1, 0.0), (0.2, 0.0), (0.3, 0.0)];
        let run = tally(&cells, |_| true, &centers, THRESHOLDS, None, 50.0);

        let card = run.lines(
            StatsDetail::TotalsWithShare,
            UnitSystem::Metric,
            Some(run.free_space_basis()),
        );
        assert!(
            card[0].contains("of free-space footprint"),
            "got {:?}",
            card[0]
        );
        assert!(card[0].contains("50%"), "got {:?}", card[0]);

        let one_site = tally(
            &cells,
            |cell| cell.center().0 < 0.005,
            &[],
            THRESHOLDS,
            None,
            50.0,
        );
        let site = one_site.lines(
            StatsDetail::TotalsWithShare,
            UnitSystem::Metric,
            Some(run.as_basis(Basis::NETWORK)),
        );
        assert!(site[0].contains("of network"), "got {:?}", site[0]);
        assert!(site[0].contains("50%"), "got {:?}", site[0]);
    }

    /// Per-band and plain totals never print a share, so a basis passed
    /// alongside them must be ignored rather than leak into the line.
    #[test]
    fn only_the_share_detail_prints_a_percentage() {
        let cells = vec![square_cell(0, 25.0)];
        let centers = vec![(0.0, 0.0), (0.1, 0.0)];
        let run = tally(&cells, |_| true, &centers, THRESHOLDS, None, 50.0);
        let basis = Some(run.free_space_basis());
        for detail in [StatsDetail::Totals, StatsDetail::PerBand] {
            let lines = run.lines(detail, UnitSystem::Metric, basis);
            assert!(
                !lines.iter().any(|line| line.contains('%')),
                "{detail:?} printed a share: {lines:?}"
            );
        }
    }

    #[test]
    fn population_reads_with_thousands_separators() {
        assert_eq!(people(0.0), "0");
        assert_eq!(people(999.4), "999");
        assert_eq!(people(1_234.6), "1,235");
        assert_eq!(people(1_234_567.0), "1,234,567");
        // A negative estimate is an artifact of scaling, not a negative crowd.
        assert_eq!(people(-5.0), "0");
    }

    /// Max Fade Margin records no owner, and the dialog keys the per-site
    /// option off exactly this.
    #[test]
    fn a_run_without_ownership_reports_no_cell_owners() {
        let cells = vec![square_cell(0, 25.0)];
        assert!(!records_cell_owners(&cells));
        assert_eq!(cell_owner(&cells[0]), None);
    }

    #[test]
    fn a_cell_names_the_node_that_won_it() {
        let mut cell = square_cell(0, 25.0);
        cell.best_unit = Some(crate::jobs::BestUnitCoverage {
            directional_margins: Vec::new(),
            nodes: std::sync::Arc::from(
                vec![
                    crate::jobs::CoverageNodeSummary {
                        id: 7,
                        name: "Ridge".to_string(),
                    },
                    crate::jobs::CoverageNodeSummary {
                        id: 9,
                        name: "Valley".to_string(),
                    },
                ]
                .into_boxed_slice(),
            ),
            winner_index: 1,
            margins: Vec::new(),
        });
        assert_eq!(cell_owner(&cell), Some(9));
        assert!(records_cell_owners(&[cell]));
    }

    /// A winner index past the end of the node list must not panic. It would
    /// mean a malformed run, and an export is not the place to crash.
    #[test]
    fn an_out_of_range_winner_names_no_owner() {
        let mut cell = square_cell(0, 25.0);
        cell.best_unit = Some(crate::jobs::BestUnitCoverage {
            directional_margins: Vec::new(),
            nodes: std::sync::Arc::from(Vec::new().into_boxed_slice()),
            winner_index: 3,
            margins: Vec::new(),
        });
        assert_eq!(cell_owner(&cell), None);
    }

    #[test]
    fn every_detail_level_has_a_label_and_a_tooltip() {
        for detail in StatsDetail::ALL {
            assert!(!detail.label().is_empty());
            assert!(!detail.hover().is_empty());
        }
    }
}

#[cfg(test)]
#[path = "coverage_stats/partition_oracle.rs"]
pub(crate) mod partition_oracle;
