// Frozen authoritative helper at the PA05 baseline.
fn oracle_top_site_results<'a>(
    results: impl IntoIterator<Item = &'a SiteFinderResult>,
    limit: usize,
) -> Vec<SiteFinderResult> {
    let limit = limit.min(100);
    let mut best: Vec<SiteFinderResult> = Vec::with_capacity(limit);
    if limit == 0 {
        return best;
    }
    for result in results {
        if !result.score.is_finite()
            || (best.len() == limit && result.score <= best[limit - 1].score)
        {
            continue;
        }
        let position = best
            .iter()
            .position(|kept| kept.score < result.score)
            .unwrap_or(best.len());
        best.insert(position, result.clone());
        if best.len() > limit {
            best.pop();
        }
    }
    best
}
