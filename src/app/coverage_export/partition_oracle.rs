// Frozen original per-site path at 0886d11; tally calls use the frozen oracle.
/// The original per-site stats path, kept verbatim as the oracle: it re-scans every cell once
/// per caption, which the production code avoids by partitioning owners once.
fn legacy_apply(
    stats: &CoverageStatsRequest,
    hexes: &[HexCell],
    legend: &mut LegendRequest,
    control: Option<&crate::export_job::ExportControl>,
) {
    let population = stats.population.as_deref();
    let run = coverage_stats::partition_oracle::legacy_tally_cancellable(
        hexes,
        |_| true,
        &stats.free_space_centers,
        stats.thresholds,
        population,
        stats.hex_res_m,
        control,
    );

    if stats.card {
        let mut lines = vec!["Whole-run evaluation".to_string()];
        lines.extend(run.lines(stats.detail, stats.units, Some(run.free_space_basis())));
        legend.summary = Some(lines);
    }

    // `zip` stops at the shorter side, which is what keeps a mismatch between
    // the two lists from captioning a site with another site's coverage.
    let network = run.as_basis(Basis::NETWORK);
    for (entry, &node_id) in legend.entries.iter_mut().zip(stats.per_site.iter()) {
        if control.is_some_and(|job| job.canceled()) {
            return;
        }
        let site = coverage_stats::partition_oracle::legacy_tally_cancellable(
            hexes,
            |cell| coverage_stats::cell_owner(cell) == Some(node_id),
            &[],
            stats.thresholds,
            population,
            stats.hex_res_m,
            control,
        );
        entry
            .lines
            .extend(site.lines(stats.detail, stats.units, Some(network)));
    }
}
