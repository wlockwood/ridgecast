// Frozen from map.rs at 72be371a60c7c96187c1e9352e8577befebc2028.
// Only parameterization and executed conversion counting were added.
/// Reference hit test: the last (topmost) row whose hex contains the pointer,
/// plus the number of hex conversions it performed (two per row visited).
fn oracle(
    base: &(impl crate::site_results::SiteResultSource + ?Sized),
    overlays: &(impl crate::site_results::SiteResultSource + ?Sized),
    pointer: (f64, f64),
) -> (Option<SiteFinderResult>, usize) {
    let mut conversions = 0;
    for res in base.iter().chain(overlays.iter()).rev() {
        let (q, r) = crate::engine::site_finder::latlon_to_hex_global(
            pointer.0,
            pointer.1,
            res.resolution_m,
        );
        let (rq, rr) =
            crate::engine::site_finder::latlon_to_hex_global(res.lat, res.lon, res.resolution_m);
        conversions += 2;
        if q == rq && r == rr {
            return (Some(res.clone()), conversions);
        }
    }
    (None, conversions)
}
