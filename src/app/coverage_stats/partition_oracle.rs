use super::*;

// Frozen copy of the original tally at 0886d11 (only the function name changed). Tests use it
// as an oracle for the partitioned tally, so do not "improve" it.
pub(crate) fn legacy_tally_cancellable(
    cells: &[HexCell],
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

    for cell in cells.iter().filter(|cell| cell_counts(cell) && keep(cell)) {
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
