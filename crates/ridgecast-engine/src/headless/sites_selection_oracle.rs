// Frozen PC08 baseline outcome construction; selection below keeps the original
// full stable sort, original rounded-key retain and post-dedup truncation.
fn legacy_outcome(
    search: &SiteSearch,
    results: &[SiteFinderResult],
    cells_evaluated: usize,
    scan_assumptions: Option<crate::engine::site_assumptions::SiteScanAssumptions>,
    stopped_early: bool,
) -> SiteSearchOutcome {
    let (distinct_candidates, results, _) = legacy_selection(results, search.keep_best);
    let candidates: Vec<SiteCandidate> = results
        .iter()
        .enumerate()
        .map(|(index, result)| {
            let total = (result.count_good
                + result.count_fair
                + result.count_marg
                + result.count_none
                + result.count_unavailable)
                .max(1) as f64;
            let covered = (result.count_good + result.count_fair + result.count_marg) as f64;
            SiteCandidate {
                target_points: result.target_points.clone(),
                evaluated_origin: result.evaluated_origin,
                rank: index + 1,
                lat: result.lat,
                lon: result.lon,
                score: result.score,
                cells_good: result.count_good,
                cells_fair: result.count_fair,
                cells_marginal: result.count_marg,
                cells_none: result.count_none,
                cells_unavailable: result.count_unavailable,
                covered_fraction: covered / total,
                resolution_m: result.resolution_m,
            }
        })
        .collect();

    let summary = match candidates.first() {
        Some(best) => format!(
            "Best candidate is {:.5}, {:.5}, reaching usable coverage over {:.0}% of the area \
             evaluated around it{}.",
            best.lat,
            best.lon,
            best.covered_fraction * 100.0,
            if stopped_early {
                " (from a scan that stopped early)"
            } else {
                ""
            }
        ),
        None => "The scan finished without finding any candidate worth reporting.".to_string(),
    };

    SiteSearchOutcome {
        failure_reason: None,
        scan_assumptions,
        bounds: search.bounds,
        distinct_candidates,
        resolution_m: search.resolution_m,
        range_m: search.range_m,
        frequency_mhz: search.frequency_mhz,
        cells_evaluated,
        candidates,
        assumptions: describe_assumptions(search),
        stopped_early,
        summary,
    }
}

/// The pre-optimisation selection: returns `(distinct places, kept results, score comparisons)`.
///
/// The stable sort puts the earliest arrival first among equal scores, so `retain` keeps the
/// best-scoring, earliest-arriving result per place. The comparison count is what the tests
/// measure the new selection's work against.
fn legacy_selection(
    results: &[SiteFinderResult],
    keep_best: usize,
) -> (usize, Vec<SiteFinderResult>, usize) {
    let mut results = results.to_vec();
    let mut comparisons = 0;
    results.sort_by(|left, right| {
        comparisons += 1;
        right.score.total_cmp(&left.score)
    });
    let mut seen = std::collections::HashSet::new();
    results.retain(|result| {
        let key = (
            (result.lat * 1e6).round() as i64,
            (result.lon * 1e6).round() as i64,
        );
        seen.insert(key)
    });
    let distinct_candidates = results.len();
    results.truncate(keep_best.clamp(1, 200));
    (distinct_candidates, results, comparisons)
}
