// Included by gaps_enrichment_tests.rs. Differs from `find_gaps_with_clusters` on purpose: it
// enriches (population, nearest node) every cluster and truncates to MAX_REPORTED_GAPS
// afterwards, so tests can prove the current path reports identically while enriching only the
// clusters it lists.
fn legacy_find_gaps(
    population: &crate::engine::population::PopulationManager,
    session: &Session,
    coverage: &CoverageArtifact,
    area: Bounds,
    threshold_db: f64,
    clusters: Vec<Vec<AreaCell>>,
) -> Result<GapReport, String> {
    area.validate()?;
    if coverage.cells.is_empty() {
        return Err(
            "this coverage result has no cells, so there is nothing to compare the area against"
                .to_string(),
        );
    }

    let inside = cells_inside(coverage, area, threshold_db);

    if inside.is_empty() {
        return Err(format!(
            "the coverage result {} does not reach this area at all, so nothing can be said \
             about it. Run start_coverage over nodes near the area first — an area with no \
             coverage cells is unknown, not uncovered.",
            coverage.id
        ));
    }

    let cell_area_km2 =
        crate::coverage_run::HEX_AREA_PER_RADIUS_SQUARED * (coverage.resolution_m / 1000.0).powi(2);
    let served_cells = count(&inside, CellVerdict::Served);
    let weak_cells = count(&inside, CellVerdict::Weak);
    let no_data_cells = count(&inside, CellVerdict::NoData);
    let evaluated = served_cells + weak_cells;

    // Whether the coverage run actually spans the area asked about. Its own
    // bounds are the honest test: a run centred elsewhere can still drop a few
    // cells inside the area without having evaluated most of it.
    let area_partly_unevaluated = coverage
        .bounds
        .map(|covered| {
            covered.min_lat > area.min_lat
                || covered.max_lat < area.max_lat
                || covered.min_lon > area.min_lon
                || covered.max_lon < area.max_lon
        })
        .unwrap_or(true);

    let mut gaps: Vec<CoverageGap> = clusters
        .into_iter()
        .map(|cluster| build_gap(population, session, &cluster, coverage, cell_area_km2))
        .collect();
    // Largest first: the biggest hole is where a fix helps most.
    gaps.sort_by_key(|gap| std::cmp::Reverse(gap.cell_count));
    for (index, gap) in gaps.iter_mut().enumerate() {
        gap.rank = index + 1;
    }
    let total_gaps = gaps.len();
    gaps.truncate(MAX_REPORTED_GAPS);

    let population_in_gaps = gaps
        .iter()
        .filter_map(|gap| gap.population)
        .fold(None, |total, value| Some(total.unwrap_or(0.0) + value));

    let served_percent = if evaluated > 0 { Some(served_cells as f64 / evaluated as f64 * 100.0) } else { None };

    let mut notes = Vec::new();
    if area_partly_unevaluated {
        notes.push(
            "The area reaches beyond what this coverage run evaluated. The part outside is \
             unknown, not uncovered: re-run start_coverage with a range that spans the whole area \
             before treating this as complete."
                .to_string(),
        );
    }
    if no_data_cells > 0 {
        notes.push(format!(
            "{no_data_cells} cell(s) inside the area carry no prediction because terrain was \
             unavailable. They are counted apart from the gaps rather than assumed to be either."
        ));
    }
    if total_gaps > gaps.len() {
        notes.push(format!(
            "{total_gaps} distinct weak spots were found; the {} largest are listed.",
            gaps.len()
        ));
    }
    notes.push(format!(
        "A cell counts as served at {threshold_db:.1} dB of fade margin or better, for the \
         receiver the coverage run assumed."
    ));

    let summary = headline(
        gaps.first(),
        Tally {
            served_cells,
            weak_cells,
            no_data_cells,
            total_gaps,
            served_percent,
        },
        threshold_db,
    );

    Ok(GapReport {
        area,
        threshold_db,
        served_cells,
        weak_cells,
        no_data_cells,
        served_percent,
        served_area_km2: served_cells as f64 * cell_area_km2,
        weak_area_km2: weak_cells as f64 * cell_area_km2,
        population_in_gaps,
        gaps,
        area_partly_unevaluated,
        notes,
        summary,
    })
}
