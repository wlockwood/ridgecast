// Frozen from map.rs at 5d1905822f98b354ff773b280ae6d1f7f86356e0.
// Only parameters, returned source ordinal, and executed edge counting added.
// The ground truth the indexed lookup is tested against: a plain scan of every polygon edge,
// returning the winning ordinal and how many edges it examined. Do not simplify it.
fn oracle(cells: &[HexCell], point: (f64, f64)) -> (Option<usize>, usize) {
    let mut hovered_coverage = None;
    let mut edges = 0;
    for (ordinal, hex) in cells.iter().enumerate() {
        let poly = &hex.polygon;
        if poly.is_empty() {
            continue;
        }
        let mut inside = false;
        let mut j = poly.len() - 1;
        for i in 0..poly.len() {
            edges += 1;
            if (poly[i].1 > point.1) != (poly[j].1 > point.1)
                && point.0
                    < (poly[j].0 - poly[i].0) * (point.1 - poly[i].1) / (poly[j].1 - poly[i].1)
                        + poly[i].0
            {
                inside = !inside;
            }
            j = i;
        }
        if inside
            && hovered_coverage.is_none_or(|current: usize| hex.snr_db > cells[current].snr_db)
        {
            hovered_coverage = Some(ordinal);
        }
    }
    (hovered_coverage, edges)
}
