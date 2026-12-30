//! Equivalence and work regressions for borrowed marginal-link selection.

use super::*;
use crate::graph::models::NodeProfile;
use crate::graph::routing::MeshNetwork;
use std::cell::Cell;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Work {
    pub summary_clones: usize,
    pub comparisons: usize,
    pub sort_items: usize,
    pub direction_set_inputs: usize,
}

// Thread-local so concurrently running tests keep separate counts; production code reports
// into it through `record_work` under `cfg(test)` only.
thread_local! {
    static WORK: Cell<Work> = Cell::new(Work::default());
}

pub(super) fn record_work(update: impl FnOnce(&mut Work)) {
    WORK.with(|counter| {
        let mut work = counter.get();
        update(&mut work);
        counter.set(work);
    });
}

// Test builds count actual Clone calls. The fields match the production derive;
// no instrumentation or custom Clone implementation exists in non-test builds.
impl Clone for LinkSummary {
    fn clone(&self) -> Self {
        record_work(|work| work.summary_clones += 1);
        Self {
            from: self.from.clone(),
            to: self.to.clone(),
            from_id: self.from_id,
            to_id: self.to_id,
            distance_m: self.distance_m,
            fade_margin_db: self.fade_margin_db,
            path_loss_db: self.path_loss_db,
            band: self.band,
            two_way: self.two_way,
        }
    }
}

fn session_with_margins(margins: &[f64]) -> Session {
    let mut mesh = MeshNetwork::new();
    for id in 0..33 {
        mesh.add_node(NodeProfile {
            id,
            name: format!("Synthetic report endpoint {id} with a distinct owned name"),
            lat: 47.0 + f64::from(id) * 0.003,
            lon: -122.0,
            enabled: id % 7 != 0,
            hidden: id % 5 == 0,
            ..NodeProfile::default()
        });
    }
    for (ordinal, &margin) in margins.iter().enumerate() {
        mesh.add_link(DirectedLink {
            source_id: (ordinal % 31) as NodeId,
            target_id: ((ordinal * 17 + 5) % 31) as NodeId,
            path_loss_db: ordinal as f64,
            snr_db: margin,
            rsl_dbm: -90.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
    }
    Session {
        id: SessionId::from_client_string("marginal-report-regression"),
        origin: None,
        migrated_on_load: false,
        dirty: false,
        mesh,
        solve_generation: 0,
    }
}

fn assert_full_overview_eq(actual: &LinkOverview, expected: &LinkOverview) {
    // Covers every serialized field and record order. Check every float's bits
    // too: JSON's null representation would otherwise hide different NaNs.
    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
    assert_eq!(
        [
            actual.margin_min_db,
            actual.margin_median_db,
            actual.margin_max_db
        ]
        .map(|value| value.map(f64::to_bits)),
        [
            expected.margin_min_db,
            expected.margin_median_db,
            expected.margin_max_db
        ]
        .map(|value| value.map(f64::to_bits))
    );
    let float_records = |overview: &LinkOverview| {
        overview
            .strongest
            .iter()
            .chain(overview.weakest.iter())
            .chain(overview.longest.iter())
            .chain(overview.most_marginal.iter())
            .map(|link| [link.distance_m, link.fade_margin_db, link.path_loss_db].map(f64::to_bits))
            .collect::<Vec<_>>()
    };
    assert_eq!(float_records(actual), float_records(expected));
    assert_eq!(
        actual
            .bands
            .iter()
            .map(|band| band.share_percent.to_bits())
            .collect::<Vec<_>>(),
        expected
            .bands
            .iter()
            .map(|band| band.share_percent.to_bits())
            .collect::<Vec<_>>()
    );
}

/// Deterministic LCG (Knuth's MMIX constants) so failures reproduce from the seed alone.
fn next_random(state: &mut u64) -> u64 {
    *state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
    *state
}

#[test]
fn randomized_overviews_match_legacy_field_for_field() {
    for seed in [1, 19, 827, 9041] {
        let mut state = seed;
        for length in [1, 2, 7, 8, 9, 31, 64, 257, 4096] {
            let margins: Vec<_> = (0..length)
                .map(|_| {
                    let value = next_random(&mut state);
                    match value % 23 {
                        0 => f64::from_bits(0xfff8_0000_0000_0042),
                        1 => f64::from_bits(0x7ff8_0000_0000_0001),
                        2 => f64::NEG_INFINITY,
                        3 => f64::INFINITY,
                        4 => -0.0,
                        5 => 0.0,
                        _ => (value % 81) as f64 - 40.0,
                    }
                })
                .collect();
            let mut session = session_with_margins(&margins);
            // Authored path loss is retained independently of fade margin.
            let mut extra = session.mesh.links().next().unwrap().clone();
            extra.path_loss_db = f64::from_bits(0x7ff8_0000_0000_0193);
            session.mesh.add_link(extra);
            let expected = legacy_describe_links(&session).unwrap();
            let actual = describe_links(&session).unwrap();
            assert_full_overview_eq(&actual, &expected);
        }
    }
    let empty = session_with_margins(&[]);
    assert_eq!(
        describe_links(&empty).unwrap_err(),
        legacy_describe_links(&empty).unwrap_err()
    );
}

#[test]
fn cutoff_and_extreme_ties_keep_the_original_source_records() {
    let mut session = session_with_margins(&[10.0; 40]);
    for id in 0..33 {
        let mut node = session.mesh.get_node(id).unwrap().clone();
        node.lat = 47.0;
        session.mesh.update_node(id, node);
    }
    let actual = describe_links(&session).unwrap();
    assert_full_overview_eq(&actual, &legacy_describe_links(&session).unwrap());
    assert_eq!(
        actual
            .most_marginal
            .iter()
            .map(|link| link.path_loss_db)
            .collect::<Vec<_>>(),
        vec![0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0]
    );
    assert_eq!(actual.weakest.unwrap().path_loss_db, 0.0);
    assert_eq!(actual.strongest.unwrap().path_loss_db, 39.0);
    assert_eq!(actual.longest.unwrap().path_loss_db, 39.0);
}

#[test]
fn total_order_keeps_nan_payloads_infinities_and_signed_zero() {
    let margins = [
        f64::from_bits(0x7ff8_0000_0000_0001),
        -0.0,
        0.0,
        f64::from_bits(0xfff8_0000_0000_0001),
        f64::NEG_INFINITY,
        f64::INFINITY,
        -2.0,
        2.0,
        -0.0,
        0.0,
        f64::from_bits(0xfff8_0000_0000_0002),
        f64::from_bits(0x7ff8_0000_0000_0002),
        -2.0,
        2.0,
    ];
    let session = session_with_margins(&margins);
    let actual = describe_links(&session).unwrap();
    assert_full_overview_eq(&actual, &legacy_describe_links(&session).unwrap());
    assert_eq!(
        actual
            .most_marginal
            .iter()
            .map(|link| link.path_loss_db)
            .collect::<Vec<_>>(),
        vec![10.0, 3.0, 4.0, 6.0, 12.0, 1.0, 8.0, 2.0]
    );
    assert_eq!(
        actual.margin_min_db.unwrap().to_bits(),
        margins[10].to_bits()
    );
    assert_eq!(
        actual.margin_max_db.unwrap().to_bits(),
        margins[11].to_bits()
    );
    assert_eq!(actual.margin_median_db.unwrap().to_bits(), 0.0f64.to_bits());
    assert_eq!(
        actual.most_marginal[5].fade_margin_db.to_bits(),
        (-0.0f64).to_bits()
    );
    assert_eq!(
        actual.most_marginal[7].fade_margin_db.to_bits(),
        0.0f64.to_bits()
    );
    assert_eq!(actual.weakest.as_ref().unwrap().path_loss_db, 10.0);
    assert_eq!(actual.strongest.as_ref().unwrap().path_loss_db, 11.0);
    let json = serde_json::to_value(actual).unwrap();
    assert!(json["strongest"]["fade_margin_db"].is_null());
    assert!(json["most_marginal"][0]["fade_margin_db"].is_null());
}

#[test]
fn overview_clones_and_sorts_only_the_returned_marginal_prefix() {
    let mut state = 174;
    let margins: Vec<_> = (0..8192)
        .map(|_| (next_random(&mut state) >> 16) as f64)
        .collect();
    let session = session_with_margins(&margins);
    WORK.with(|counter| counter.set(Work::default()));
    let expected = legacy_describe_links(&session).unwrap();
    let legacy_work = WORK.with(Cell::get);
    WORK.with(|counter| counter.set(Work::default()));
    let actual = describe_links(&session).unwrap();
    let actual_work = WORK.with(Cell::get);
    assert_full_overview_eq(&actual, &expected);
    eprintln!(
        "marginal overview: links={}, legacy={legacy_work:?}, actual={actual_work:?}",
        margins.len()
    );
    assert_eq!(legacy_work.summary_clones, margins.len() + 3);
    assert_eq!(legacy_work.sort_items, margins.len());
    assert_eq!(legacy_work.direction_set_inputs, margins.len());
    assert_eq!(
        (
            actual_work.summary_clones,
            actual_work.sort_items,
            actual_work.direction_set_inputs
        ),
        (11, 8, 0)
    );
}

#[test]
fn slice_and_overview_direction_counts_preserve_every_three_node_graph() {
    for mask in 0..512 {
        let mut session = session_with_margins(&[]);
        let mut links = Vec::new();
        for source in 0..3 {
            for target in 0..3 {
                if mask & (1 << (source * 3 + target)) != 0 {
                    for margin in [1.0, 2.0] {
                        let link = DirectedLink {
                            source_id: source,
                            target_id: target,
                            path_loss_db: 120.0,
                            snr_db: margin,
                            rsl_dbm: -90.0,
                            receiver_noise: None,
                            provenance: Default::default(),
                        };
                        session.mesh.add_link(link.clone());
                        links.push(link);
                    }
                }
            }
        }
        let expected = legacy_count_directions(&links);
        assert_eq!(count_directions(&links), expected, "mask={mask}");
        if !links.is_empty() {
            let actual = describe_links(&session).unwrap();
            assert_eq!(
                (actual.one_way_pairs, actual.two_way_pairs),
                expected,
                "mask={mask}"
            );
        }
    }
}

// Frozen pre-PC07 reporting algorithm: full stable sort and owned link copy.
fn legacy_describe_links(session: &Session) -> Result<LinkOverview, String> {
    let mesh = &session.mesh;
    if mesh.links().next().is_none() {
        return Err(
            "this network has no calculated links. Run solve_links first: links are a result of \
             the propagation model, not something stored in the file."
                .to_string(),
        );
    }

    let config = &mesh.config;
    let (snr_good, snr_fair, snr_marginal) = (
        config.snr_color_good,
        config.snr_color_fair,
        config.snr_color_marginal,
    );
    let name_of = |id: NodeId| {
        mesh.get_node(id)
            .map(|node| node.name.clone())
            .unwrap_or_else(|| format!("node {id}"))
    };

    // Directed pairs present, so the reverse direction can be looked up.
    let directed: std::collections::HashSet<(NodeId, NodeId)> = mesh
        .links()
        .map(|link| (link.source_id, link.target_id))
        .collect();

    let summaries: Vec<LinkSummary> = mesh
        .links()
        .map(|link| {
            let distance_m = match (mesh.get_node(link.source_id), mesh.get_node(link.target_id)) {
                (Some(from), Some(to)) => {
                    crate::engine::terrain::haversine_distance_m(from.lat, from.lon, to.lat, to.lon)
                }
                _ => 0.0,
            };
            let band =
                crate::coverage_bands::signal_band(link.snr_db, snr_good, snr_fair, snr_marginal);
            LinkSummary {
                from: name_of(link.source_id),
                to: name_of(link.target_id),
                from_id: link.source_id,
                to_id: link.target_id,
                distance_m,
                fade_margin_db: link.snr_db,
                path_loss_db: link.path_loss_db,
                band: band.label(),
                two_way: directed.contains(&(link.target_id, link.source_id)),
            }
        })
        .collect();

    let mut margins: Vec<f64> = summaries.iter().map(|link| link.fade_margin_db).collect();
    margins.sort_by(f64::total_cmp);
    let median = median_of(&margins);

    let mut bands: Vec<BandCount> = crate::coverage_bands::SignalBand::ALL
        .iter()
        .map(|band| {
            let links = summaries
                .iter()
                .filter(|link| link.band == band.label())
                .count();
            BandCount {
                band: band.label(),
                links,
                share_percent: if summaries.is_empty() {
                    0.0
                } else {
                    links as f64 / summaries.len() as f64 * 100.0
                },
            }
        })
        .collect();
    bands.retain(|band| band.links > 0);

    let strongest = summaries
        .iter()
        .max_by(|left, right| left.fade_margin_db.total_cmp(&right.fade_margin_db))
        .cloned();
    let weakest = summaries
        .iter()
        .min_by(|left, right| left.fade_margin_db.total_cmp(&right.fade_margin_db))
        .cloned();
    let longest = summaries
        .iter()
        .max_by(|left, right| left.distance_m.total_cmp(&right.distance_m))
        .cloned();

    let mut most_marginal = summaries.clone();
    record_work(|work| work.sort_items += most_marginal.len());
    most_marginal.sort_by(|left, right| {
        record_work(|work| work.comparisons += 1);
        left.fade_margin_db.total_cmp(&right.fade_margin_db)
    });
    most_marginal.truncate(REPORT_LIST_LENGTH);

    let degrees = node_degrees(session, &directed);
    let most_connected: Vec<NodeDegree> =
        degrees.iter().take(REPORT_LIST_LENGTH).cloned().collect();
    let nodes_with_no_links: Vec<String> = degrees
        .iter()
        .filter(|degree| degree.any_neighbours == 0)
        .map(|degree| degree.name.clone())
        .collect();

    let (one_way_pairs, two_way_pairs) =
        legacy_count_directions(&mesh.links().cloned().collect::<Vec<_>>());

    let summary = format!(
        "{} directed link(s): {two_way_pairs} usable two-way pair(s) and {one_way_pairs} that \
         close one way only. Margins run {:.1} to {:.1} dB, median {:.1} dB.{}{}",
        summaries.len(),
        margins.first().copied().unwrap_or(f64::NAN),
        margins.last().copied().unwrap_or(f64::NAN),
        median.unwrap_or(f64::NAN),
        most_connected
            .first()
            .map(|best| format!(
                " Best connected is {} with {} two-way neighbour(s).",
                best.name, best.two_way_neighbours
            ))
            .unwrap_or_default(),
        if nodes_with_no_links.is_empty() {
            String::new()
        } else {
            format!(
                " {} node(s) have no links at all.",
                nodes_with_no_links.len()
            )
        }
    );

    Ok(LinkOverview {
        directed_links: summaries.len(),
        two_way_pairs,
        one_way_pairs,
        nodes_with_no_links,
        margin_min_db: margins.first().copied(),
        margin_median_db: median,
        margin_max_db: margins.last().copied(),
        bands,
        strongest,
        weakest,
        longest,
        most_marginal,
        most_connected,
        summary,
    })
}

fn legacy_count_directions(links: &[DirectedLink]) -> (usize, usize) {
    use std::collections::HashSet;
    let directed: HashSet<(u32, u32)> = links
        .iter()
        .map(|link| {
            record_work(|work| work.direction_set_inputs += 1);
            (link.source_id, link.target_id)
        })
        .collect();
    let mut two_way = 0usize;
    let mut one_way = 0usize;
    for &(source, target) in &directed {
        // Count each unordered pair once, from its lower-numbered end.
        if source > target && directed.contains(&(target, source)) {
            continue;
        }
        if directed.contains(&(target, source)) {
            two_way += 1;
        } else {
            one_way += 1;
        }
    }
    (one_way, two_way)
}
