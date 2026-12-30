//! Solving a network's links, as a job.
//!
//! Analysis needs calculated links. A network file can retain passing links and
//! sparse evidence for evaluated, below-margin, or pruned pairs. This operation
//! reuses matching evidence and evaluates remaining unknown directions.
//!
//! The solve itself lives in [`crate::link_solve`], shared with the desktop
//! application so both produce identical answers. This module is the job wrapper:
//! it drains the progress channel, reports phases, and writes the finished links
//! back into the session.

use super::engine::Engine;
use super::jobs::JobContext;
use super::session::{Session, SessionId, SessionStore};
use crate::graph::models::{DirectedLink, NodeId};
use crate::jobs::CalcMessage;
use crate::link_solve::LinkSolve;
use std::sync::mpsc;
use std::time::Duration;

/// What a finished solve produced.
#[derive(Clone, Debug, serde::Serialize)]
pub struct LinkSolveOutcome {
    pub session_id: SessionId,
    /// Nodes that took part: every enabled node. `build_solve` filters on `enabled` only, so
    /// hidden-but-enabled nodes are included.
    pub nodes_considered: usize,
    /// Directed pairs the model was asked about.
    pub pairs_evaluated: usize,
    /// Links that closed. A pair appears twice when it closes both ways.
    pub links_found: usize,
    /// Pairs that closed in one direction only, which is usually worth knowing:
    /// a one-way link is not a usable link.
    pub one_way_pairs: usize,
    /// Distinct pairs that closed in both directions.
    pub two_way_pairs: usize,
    /// What the LiDAR plan needed, when the run built one.
    pub lidar_summary: Option<String>,
    /// Notes worth passing on, such as a LiDAR fetch that stopped early.
    pub notes: Vec<String>,
    pub summary: String,
}

/// Runs a full link solve against a session and stores the result in it.
///
/// Blocks until the solve finishes, so it runs inside a job worker. The links are written
/// into the session, so a later `save_network` persists them and [`super::analyze`] can read
/// them.
///
/// `Err` when fewer than two nodes are enabled, the job was cancelled, the solve ended
/// without finishing, or the network was edited (or a newer solve started) while this one ran;
/// in the last two cases the computed links are discarded rather than stored against a
/// network they no longer describe.
pub fn run_solve(
    engine: &Engine,
    sessions: &SessionStore,
    id: &SessionId,
    context: &JobContext,
) -> Result<LinkSolveOutcome, String> {
    // Read everything the solve needs under the lock, then release it: the run
    // takes minutes, and holding a session locked for that long would block every
    // other request touching the same network.
    let (solve, nodes_considered, initial_topology_revision, solve_gen) =
        sessions.with_mut(id, |session| {
            // The generation identifies this run; a later solve bumps it, which makes this
            // one's write-back fail below instead of overwriting newer links.
            session.solve_generation = session.solve_generation.wrapping_add(1);
            let (solve, count) = build_solve(engine, session);
            (
                solve,
                count,
                session.mesh.topology_revision(),
                session.solve_generation,
            )
        })?;
    if nodes_considered < 2 {
        return Err(format!(
            "this network has {nodes_considered} enabled node(s); a link solve needs at least two"
        ));
    }

    let lidar_storage = solve.lidar_storage.clone();
    let (sender, receiver) = mpsc::channel::<CalcMessage>();
    context.set_phase("sampling noise floors");

    let solve_cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_cancel = solve_cancel.clone();
    let worker = std::thread::Builder::new()
        .name("ridgecast-link-solve".to_string())
        .spawn(move || {
            solve
                .with_cancel(worker_cancel)
                .run(sender, crate::jobs::Wake::noop())
        })
        .map_err(|error| format!("could not start the solve thread: {error}"))?;

    let mut links: Vec<DirectedLink> = Vec::new();
    let mut link_cache = None;
    let mut link_inputs = None;
    let mut pairs_evaluated = 0usize;
    let mut notes = Vec::new();
    let mut finished = false;

    loop {
        match receiver.recv_timeout(Duration::from_millis(500)) {
            Ok(CalcMessage::PartialResult(batch)) => links.extend(batch),
            Ok(CalcMessage::LinkCacheStarted(cache)) => link_cache = Some(cache),
            Ok(CalcMessage::LinkCacheRecords(records)) => {
                if let Some(cache) = &mut link_cache {
                    cache.append(records);
                }
            }
            Ok(CalcMessage::LinkInputs(inputs)) => link_inputs = Some(inputs),
            Ok(CalcMessage::Progress(done, total, status)) => {
                pairs_evaluated = total;
                context.set_progress(done as u64, Some(total as u64));
                // The status line is where the solve reports a LiDAR fetch that
                // stopped, which a caller should pass on rather than silently
                // treating the run as clean.
                if status.contains("stopped") {
                    notes.push(status);
                } else {
                    context.set_phase(status);
                }
            }
            Ok(CalcMessage::Phases(_))
            | Ok(CalcMessage::NodeStages(_, _))
            | Ok(CalcMessage::NodesRetired(_))
            | Ok(CalcMessage::NoiseResults(_, _)) => {}
            Ok(CalcMessage::Finished) => {
                finished = true;
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if context.is_cancelled() {
                    break;
                }
            }
            // The solve dropped its sender without a final message.
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    // Explicit cancellation lets the worker publish its bounded completed tail
    // before it exits; all file/session state is still revision-guarded below.
    solve_cancel.store(true, std::sync::atomic::Ordering::Release);
    let _ = worker.join();
    // Retain the worker's final partial evidence, including its sub-batch tail.
    for message in receiver.try_iter() {
        match message {
            CalcMessage::LinkCacheStarted(cache) => link_cache = Some(cache),
            CalcMessage::LinkCacheRecords(records) => {
                if let Some(cache) = &mut link_cache {
                    cache.append(records);
                }
            }
            _ => {}
        }
    }
    drop(receiver);

    sessions.with_mut(id, |session| {
        if session.mesh.topology_revision() == initial_topology_revision
            && session.solve_generation == solve_gen
            && link_cache.is_some()
        {
            session.mesh.network_link_cache = link_cache.clone();
        }
    })?;
    if context.is_cancelled() {
        return Err("cancelled".to_string());
    }
    if !finished {
        return Err(
            "the link solve ended without finishing; the terrain data may be unavailable"
                .to_string(),
        );
    }

    let lidar_summary = lidar_storage
        .lock()
        .map(|held| held.clone())
        .unwrap_or(None);

    let (one_way_pairs, two_way_pairs) = count_directions(&links);
    let links_found = links.len();
    let summary = format!(
        "{links_found} directed link(s) closed between {nodes_considered} node(s): \
         {two_way_pairs} usable two-way pair(s) and {one_way_pairs} that close one way only."
    );

    // Written back under the lock, replacing whatever was there: these links were
    // solved against the network as it is now.
    sessions.with_mut(id, |session| {
        if session.mesh.topology_revision() != initial_topology_revision {
            return Err(
                "network was modified while the link solve was running; calculated links are stale"
                    .to_string(),
            );
        }
        if session.solve_generation != solve_gen {
            return Err(
                "a newer link solve was started; obsolete solve results discarded".to_string(),
            );
        }
        session.mesh.clear_links();
        session.mesh.links_inputs = link_inputs;
        session.mesh.network_link_cache = link_cache;
        for link in links {
            session.mesh.add_link(link);
        }
        Ok(())
    })??;

    Ok(LinkSolveOutcome {
        session_id: id.clone(),
        nodes_considered,
        pairs_evaluated,
        links_found,
        one_way_pairs,
        two_way_pairs,
        lidar_summary,
        notes,
        summary,
    })
}

/// One link, named and measured.
#[cfg_attr(not(test), derive(Clone))]
#[derive(Debug, serde::Serialize)]
pub struct LinkSummary {
    pub from: String,
    pub to: String,
    pub from_id: NodeId,
    pub to_id: NodeId,
    pub distance_m: f64,
    pub fade_margin_db: f64,
    pub path_loss_db: f64,
    /// Which band this margin falls in, using the network's own thresholds.
    pub band: &'static str,
    /// Whether the reverse direction also closes. A link that works one way is
    /// not a usable link.
    pub two_way: bool,
}

/// How many links fall in one signal band.
#[derive(Clone, Debug, serde::Serialize)]
pub struct BandCount {
    pub band: &'static str,
    pub links: usize,
    /// Share of all directed links, as a percentage.
    pub share_percent: f64,
}

/// A node and how many others it reaches.
#[derive(Clone, Debug, serde::Serialize)]
pub struct NodeDegree {
    pub node_id: NodeId,
    pub name: String,
    /// Distinct neighbours reachable in both directions. The number that matters
    /// for resilience: a one-way neighbour is not somewhere traffic can go.
    pub two_way_neighbours: usize,
    /// Distinct neighbours reachable in at least one direction.
    pub any_neighbours: usize,
}

/// What the solved links look like as a whole.
#[derive(Clone, Debug, serde::Serialize)]
pub struct LinkOverview {
    /// Directed links. A pair that closes both ways counts twice here.
    pub directed_links: usize,
    /// Distinct pairs that close in both directions: the usable connections.
    pub two_way_pairs: usize,
    /// Distinct pairs that close one way only. Worth attention: these look like
    /// connectivity on a map and are not.
    pub one_way_pairs: usize,
    pub nodes_with_no_links: Vec<String>,
    /// Fade margin across all directed links, in dB.
    pub margin_min_db: Option<f64>,
    pub margin_median_db: Option<f64>,
    pub margin_max_db: Option<f64>,
    pub bands: Vec<BandCount>,
    pub strongest: Option<LinkSummary>,
    pub weakest: Option<LinkSummary>,
    pub longest: Option<LinkSummary>,
    /// Links closest to failing, weakest first. These are where a network breaks.
    pub most_marginal: Vec<LinkSummary>,
    /// Best-connected nodes first.
    pub most_connected: Vec<NodeDegree>,
    pub summary: String,
}

/// How many marginal links and well-connected nodes to list.
const REPORT_LIST_LENGTH: usize = 8;

/// Describes the solved links as a whole: how many, how strong, which are
/// closest to failing, and which nodes are best connected.
///
/// Answers the questions a person asks about a network without wanting a dump of
/// every link: a 70-node network has hundreds, and reading them is not the same
/// as understanding them.
pub fn describe_links(session: &Session) -> Result<LinkOverview, String> {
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

    let most_marginal = most_marginal_links(&summaries);

    let degrees = node_degrees(session, &directed);
    let most_connected: Vec<NodeDegree> =
        degrees.iter().take(REPORT_LIST_LENGTH).cloned().collect();
    let nodes_with_no_links: Vec<String> = degrees
        .iter()
        .filter(|degree| degree.any_neighbours == 0)
        .map(|degree| degree.name.clone())
        .collect();

    let (one_way_pairs, two_way_pairs) = count_pair_directions(&directed);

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

/// The `REPORT_LIST_LENGTH` lowest-margin links, weakest first. Uses partial selection so a
/// network with thousands of links is not fully sorted; ties resolve by original order.
fn most_marginal_links(summaries: &[LinkSummary]) -> Vec<LinkSummary> {
    let mut selected: Vec<_> = summaries.iter().enumerate().collect();
    let compare = |left: &(usize, &LinkSummary), right: &(usize, &LinkSummary)| {
        #[cfg(test)]
        report_tests::record_work(|work| work.comparisons += 1);
        left.1
            .fade_margin_db
            .total_cmp(&right.1.fade_margin_db)
            .then(left.0.cmp(&right.0))
    };
    // The ordinal reproduces the full stable sort's tie winners even though
    // selection rearranges entries. Keep total_cmp's NaN and signed-zero order.
    if selected.len() > REPORT_LIST_LENGTH {
        selected.select_nth_unstable_by(REPORT_LIST_LENGTH, compare);
        selected.truncate(REPORT_LIST_LENGTH);
    }
    #[cfg(test)]
    report_tests::record_work(|work| work.sort_items += selected.len());
    selected.sort_unstable_by(compare);
    selected.into_iter().map(|(_, link)| link.clone()).collect()
}

/// Distinct-neighbour tallies for one node: `any` counts either direction, `two_way` only
/// mutual pairs.
#[derive(Clone, Copy, Default)]
struct NeighbourCounts {
    two_way: usize,
    any: usize,
}

/// Every enabled node with its neighbour counts, best connected first.
fn node_degrees(
    session: &Session,
    directed: &std::collections::HashSet<(NodeId, NodeId)>,
) -> Vec<NodeDegree> {
    let mut counts: std::collections::HashMap<NodeId, NeighbourCounts> = session
        .mesh
        .nodes()
        .filter(|node| node.enabled)
        .map(|node| (node.id, NeighbourCounts::default()))
        .collect();
    if counts.is_empty() {
        return Vec::new();
    }

    // The set already deduplicates directed pairs. Count a mutual pair only
    // from its lower-ID endpoint, so each distinct neighbour adds once. This
    // visits E pairs once, with O(V) counters instead of scanning E for every
    // enabled node. Disabled neighbours still contribute to enabled endpoints.
    for &(from, to) in directed {
        #[cfg(test)]
        tests::DEGREE_PAIR_VISITS.with(|visits| visits.set(visits.get() + 1));
        let two_way = directed.contains(&(to, from));
        if two_way && from > to {
            continue;
        }
        if let Some(count) = counts.get_mut(&from) {
            count.any += 1;
            count.two_way += usize::from(two_way);
        }
        // A self-link is its own reverse and contributes one neighbour.
        if from != to
            && let Some(count) = counts.get_mut(&to)
        {
            count.any += 1;
            count.two_way += usize::from(two_way);
        }
    }

    // Emit the original records, retaining names and stable ties even when
    // multiple enabled profiles carry the same ID.
    let mut degrees: Vec<NodeDegree> = session
        .mesh
        .nodes()
        .filter(|node| node.enabled)
        .map(|node| {
            let count = counts.get(&node.id).copied().unwrap_or_default();
            NodeDegree {
                node_id: node.id,
                name: node.name.clone(),
                two_way_neighbours: count.two_way,
                any_neighbours: count.any,
            }
        })
        .collect();
    // Two-way first: a one-way neighbour is not somewhere traffic can go, so it
    // should not lift a node above one with real connections.
    degrees.sort_by(|left, right| {
        right
            .two_way_neighbours
            .cmp(&left.two_way_neighbours)
            .then(right.any_neighbours.cmp(&left.any_neighbours))
            .then(left.node_id.cmp(&right.node_id))
    });
    degrees
}

/// Median of a sorted slice, averaging the middle pair when the count is even.
fn median_of(sorted: &[f64]) -> Option<f64> {
    match sorted.len() {
        0 => None,
        n if n % 2 == 1 => Some(sorted[n / 2]),
        n => Some((sorted[n / 2 - 1] + sorted[n / 2]) / 2.0),
    }
}

/// Builds the solve inputs from a session, mirroring what the application does. Returns the
/// solve and the number of enabled nodes in it. Snapshots the engine's settings, so later
/// settings changes do not affect a run already started. `target: None` means all pairs, and
/// `cancel: None` here; the job wrapper attaches its cancellation flag.
fn build_solve(engine: &Engine, session: &Session) -> (LinkSolve, usize) {
    let nodes: Vec<_> = session
        .mesh
        .nodes()
        .filter(|node| node.enabled)
        .filter_map(|node| session.mesh.resolve_node(node.id))
        .collect();
    let count = nodes.len();
    let propagation = engine.propagation();
    (
        LinkSolve {
            cache: Some(std::sync::Arc::new(
                crate::engine::link_cache::LinkCache::new(engine.cache_root()),
            )),
            nodes,
            target: None,
            frequency_mhz: session.mesh.frequency_mhz,
            snr_marginal_db: session.mesh.config.snr_color_marginal,
            ambient_noise: session.mesh.config.ambient_noise.clone(),
            land_cover_config: engine.land_cover_config(),
            terrain: engine.terrain().clone(),
            land_cover: engine.land_cover().clone(),
            population: engine.population().clone(),
            lidar_storage: Default::default(),
            population_data_revision: engine.population().data_revision(),
            propagation_status: format!(
                "Evaluating terrain and {} model",
                propagation.model.coverage_model().label()
            ),
            propagation,
            cancel: None,
            saved_links: session.mesh.network_link_cache.as_ref().map(|cache| {
                crate::link_solve::SavedLinks {
                    inputs: cache.inputs.clone(),
                    links: Vec::new(),
                    cache: Some(cache.clone()),
                }
            }),
        },
        count,
    )
}

/// Counts pairs that closed one way against both ways.
///
/// Worth separating: a pair that closes only downlink is not a usable link, and a
/// raw directed count hides that entirely.
fn count_directions(links: &[DirectedLink]) -> (usize, usize) {
    use std::collections::HashSet;
    let directed: HashSet<(u32, u32)> = links
        .iter()
        .map(|link| {
            #[cfg(test)]
            report_tests::record_work(|work| work.direction_set_inputs += 1);
            (link.source_id, link.target_id)
        })
        .collect();
    count_pair_directions(&directed)
}

/// Returns `(one_way, two_way)` distinct-pair counts, in that order (the summaries read
/// "two-way ... one-way"), so destructure with care. A self-link counts as a two-way pair.
fn count_pair_directions(directed: &std::collections::HashSet<(NodeId, NodeId)>) -> (usize, usize) {
    let mut two_way = 0usize;
    let mut one_way = 0usize;
    for &(source, target) in directed {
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

#[cfg(test)]
#[path = "links/report_tests.rs"]
mod report_tests;

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static DEGREE_PAIR_VISITS: std::cell::Cell<usize> = const {
            std::cell::Cell::new(0)
        };
    }

    // The pre-aggregation algorithm is deliberately independent of the new
    // counters: it deduplicates each node's neighbours with sets.
    fn legacy_node_degrees(
        session: &Session,
        directed: &std::collections::HashSet<(NodeId, NodeId)>,
    ) -> (Vec<NodeDegree>, usize) {
        let mut visits = 0;
        let mut degrees = Vec::new();
        for node in session.mesh.nodes().filter(|node| node.enabled) {
            let mut two_way = std::collections::HashSet::new();
            let mut any = std::collections::HashSet::new();
            for &(from, to) in directed {
                visits += 1;
                if from == node.id {
                    any.insert(to);
                    if directed.contains(&(to, from)) {
                        two_way.insert(to);
                    }
                } else if to == node.id {
                    any.insert(from);
                }
            }
            degrees.push(NodeDegree {
                node_id: node.id,
                name: node.name.clone(),
                two_way_neighbours: two_way.len(),
                any_neighbours: any.len(),
            });
        }
        degrees.sort_by_key(|degree| {
            (
                std::cmp::Reverse(degree.two_way_neighbours),
                std::cmp::Reverse(degree.any_neighbours),
                degree.node_id,
            )
        });
        (degrees, visits)
    }

    fn degree_session(mesh: MeshNetwork) -> Session {
        Session {
            id: SessionId::from_client_string("degree-regression"),
            origin: None,
            migrated_on_load: false,
            dirty: false,
            mesh,
            solve_generation: 0,
        }
    }

    fn degree_edge_cases() -> Session {
        let mut mesh = MeshNetwork::new();
        // Reverse insertion order checks that equal degrees are ranked by ID.
        for id in (1..=12).rev() {
            let mut profile = node(id, &format!("Node {id}"), 47.0);
            profile.enabled = id != 8;
            profile.hidden = id == 7;
            mesh.add_node(profile);
        }
        mesh.update_node(1, node(1, "Hub", 47.0));
        mesh.add_node(node(14, "Duplicate placeholder", 47.0));
        // update_node can retain multiple profiles with the same ID. Both
        // enabled records must survive, with their own names and stable order.
        mesh.update_node(14, node(1, "Hub duplicate", 47.0));
        for link in [
            margin_link(1, 2, 25.0),
            margin_link(2, 1, 24.0),
            margin_link(1, 2, 23.0),
            margin_link(3, 1, 12.0),
            margin_link(1, 4, 3.0),
            margin_link(4, 1, 2.0),
            margin_link(5, 5, -1.0),
            margin_link(8, 6, 0.0),
        ] {
            mesh.add_link(link);
        }
        degree_session(mesh)
    }

    #[test]
    fn degrees_preserve_incoming_disabled_self_duplicate_and_isolated_records() {
        let session = degree_edge_cases();
        let directed = session
            .mesh
            .links()
            .map(|link| (link.source_id, link.target_id))
            .collect();
        let actual = node_degrees(&session, &directed);
        let (legacy, _) = legacy_node_degrees(&session, &directed);
        assert_eq!(
            serde_json::to_value(&actual).unwrap(),
            serde_json::to_value(legacy).unwrap()
        );
        let records: Vec<_> = actual
            .iter()
            .map(|degree| {
                (
                    degree.node_id,
                    degree.name.as_str(),
                    degree.two_way_neighbours,
                    degree.any_neighbours,
                )
            })
            .collect();
        assert_eq!(
            records,
            vec![
                (1, "Hub", 2, 3),
                (1, "Hub duplicate", 2, 3),
                (2, "Node 2", 1, 1),
                (4, "Node 4", 1, 1),
                (5, "Node 5", 1, 1),
                (3, "Node 3", 0, 1),
                (6, "Node 6", 0, 1),
                (7, "Node 7", 0, 0),
                (9, "Node 9", 0, 0),
                (10, "Node 10", 0, 0),
                (11, "Node 11", 0, 0),
                (12, "Node 12", 0, 0),
            ]
        );
    }

    #[test]
    fn degrees_match_legacy_for_every_three_node_graph_and_enabled_subset() {
        for enabled_mask in 0..8 {
            let mut mesh = MeshNetwork::new();
            for id in 0..3 {
                let mut profile = node(id, &format!("Node {id}"), 47.0);
                profile.enabled = enabled_mask & (1 << id) != 0;
                mesh.add_node(profile);
            }
            let session = degree_session(mesh);
            for pair_mask in 0..512 {
                let mut directed = std::collections::HashSet::new();
                for from in 0..3 {
                    for to in 0..3 {
                        if pair_mask & (1 << (from * 3 + to)) != 0 {
                            directed.insert((from, to));
                        }
                    }
                }
                let (expected, _) = legacy_node_degrees(&session, &directed);
                assert_eq!(
                    serde_json::to_value(node_degrees(&session, &directed)).unwrap(),
                    serde_json::to_value(expected).unwrap(),
                    "enabled_mask={enabled_mask}, pair_mask={pair_mask}"
                );
            }
        }
    }

    #[test]
    fn complete_overview_preserves_degree_ranking_and_every_other_field() {
        use serde_json::json;
        // All coordinates coincide so the independently specified report has
        // exact distances, with the final link winning the longest-link tie.
        let summary = |from, to, from_id, to_id, margin, band, two_way| {
            json!({
                "from": from, "to": to, "from_id": from_id, "to_id": to_id,
                "distance_m": 0.0, "fade_margin_db": margin,
                "path_loss_db": 120.0, "band": band, "two_way": two_way
            })
        };
        let strongest = summary("Hub", "Node 2", 1, 2, 25.0, "Good", true);
        let weakest = summary("Node 5", "Node 5", 5, 5, -1.0, "Poor", true);
        let longest = summary("Node 8", "Node 6", 8, 6, 0.0, "Poor", false);
        let expected = json!({
            "directed_links": 8, "two_way_pairs": 3, "one_way_pairs": 2,
            "nodes_with_no_links": ["Node 7", "Node 9", "Node 10", "Node 11", "Node 12"],
            "margin_min_db": -1.0, "margin_median_db": 7.5, "margin_max_db": 25.0,
            "bands": [
                {"band": "Good", "links": 3, "share_percent": 37.5},
                {"band": "Fair", "links": 1, "share_percent": 12.5},
                {"band": "Marginal", "links": 2, "share_percent": 25.0},
                {"band": "Poor", "links": 2, "share_percent": 25.0}
            ],
            "strongest": strongest, "weakest": weakest, "longest": longest,
            "most_marginal": [
                weakest, longest,
                summary("Node 4", "Hub", 4, 1, 2.0, "Marginal", true),
                summary("Hub", "Node 4", 1, 4, 3.0, "Marginal", true),
                summary("Node 3", "Hub", 3, 1, 12.0, "Fair", false),
                summary("Hub", "Node 2", 1, 2, 23.0, "Good", true),
                summary("Node 2", "Hub", 2, 1, 24.0, "Good", true),
                strongest
            ],
            "most_connected": [
                {"node_id": 1, "name": "Hub", "two_way_neighbours": 2, "any_neighbours": 3},
                {"node_id": 1, "name": "Hub duplicate", "two_way_neighbours": 2, "any_neighbours": 3},
                {"node_id": 2, "name": "Node 2", "two_way_neighbours": 1, "any_neighbours": 1},
                {"node_id": 4, "name": "Node 4", "two_way_neighbours": 1, "any_neighbours": 1},
                {"node_id": 5, "name": "Node 5", "two_way_neighbours": 1, "any_neighbours": 1},
                {"node_id": 3, "name": "Node 3", "two_way_neighbours": 0, "any_neighbours": 1},
                {"node_id": 6, "name": "Node 6", "two_way_neighbours": 0, "any_neighbours": 1},
                {"node_id": 7, "name": "Node 7", "two_way_neighbours": 0, "any_neighbours": 0}
            ],
            "summary": "8 directed link(s): 3 usable two-way pair(s) and 2 that close one way only. Margins run -1.0 to 25.0 dB, median 7.5 dB. Best connected is Hub with 2 two-way neighbour(s). 5 node(s) have no links at all."
        });
        assert_eq!(
            serde_json::to_value(describe_links(&degree_edge_cases()).unwrap()).unwrap(),
            expected
        );
    }

    fn assert_single_pair_scan(node_count: NodeId, dense: bool) {
        let mut mesh = MeshNetwork::new();
        for id in 0..node_count {
            mesh.add_node(node(id, &format!("Node {id}"), 47.0));
        }
        let session = degree_session(mesh);
        let mut directed = std::collections::HashSet::new();
        for from in 0..node_count {
            if dense {
                for to in 0..node_count {
                    if from != to {
                        directed.insert((from, to));
                    }
                }
            } else if from + 1 < node_count {
                directed.insert((from, from + 1));
            }
        }
        let started = std::time::Instant::now();
        let (legacy, legacy_visits) = legacy_node_degrees(&session, &directed);
        let legacy_elapsed = started.elapsed();
        DEGREE_PAIR_VISITS.with(|visits| visits.set(0));
        let started = std::time::Instant::now();
        let actual = node_degrees(&session, &directed);
        let actual_elapsed = started.elapsed();
        let actual_visits = DEGREE_PAIR_VISITS.with(std::cell::Cell::get);
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(legacy).unwrap()
        );
        eprintln!(
            "degree aggregation: nodes={node_count}, dense={dense}, distinct_pairs={}, \
             legacy_visits={legacy_visits}, actual_visits={actual_visits}, \
             legacy_elapsed={legacy_elapsed:?}, actual_elapsed={actual_elapsed:?}",
            directed.len()
        );
        assert_eq!(legacy_visits, node_count as usize * directed.len());
        assert_eq!(actual_visits, directed.len());
    }

    #[test]
    fn sparse_degrees_visit_each_directed_pair_once() {
        assert_single_pair_scan(256, false);
    }

    #[test]
    fn dense_degrees_visit_each_directed_pair_once() {
        assert_single_pair_scan(96, true);
    }

    fn link(source: u32, target: u32) -> DirectedLink {
        DirectedLink {
            source_id: source,
            target_id: target,
            path_loss_db: 100.0,
            snr_db: 10.0,
            rsl_dbm: -90.0,
            receiver_noise: None,
            provenance: Default::default(),
        }
    }

    #[test]
    fn a_pair_closing_both_ways_counts_once_as_two_way() {
        let (one_way, two_way) = count_directions(&[link(1, 2), link(2, 1)]);
        assert_eq!((one_way, two_way), (0, 1));
    }

    #[test]
    fn a_pair_closing_one_way_is_reported_separately() {
        let (one_way, two_way) = count_directions(&[link(1, 2)]);
        assert_eq!((one_way, two_way), (1, 0));
    }

    #[test]
    fn a_mixed_network_separates_the_two_kinds() {
        let (one_way, two_way) =
            count_directions(&[link(1, 2), link(2, 1), link(2, 3), link(3, 2), link(3, 4)]);
        assert_eq!((one_way, two_way), (1, 2));
    }

    #[test]
    fn an_empty_result_counts_nothing() {
        assert_eq!(count_directions(&[]), (0, 0));
    }

    #[test]
    fn duplicate_directed_links_do_not_inflate_the_count() {
        let (one_way, two_way) = count_directions(&[link(1, 2), link(1, 2), link(2, 1)]);
        assert_eq!((one_way, two_way), (0, 1));
    }

    use crate::graph::models::NodeProfile;
    use crate::graph::routing::MeshNetwork;
    use crate::headless::session::SessionStore;

    fn node(id: NodeId, name: &str, lat: f64) -> NodeProfile {
        NodeProfile {
            id,
            name: name.to_string(),
            lat,
            lon: -122.0,
            ..NodeProfile::default()
        }
    }

    fn margin_link(source: NodeId, target: NodeId, snr: f64) -> DirectedLink {
        DirectedLink {
            source_id: source,
            target_id: target,
            path_loss_db: 120.0,
            snr_db: snr,
            rsl_dbm: -90.0,
            receiver_noise: None,
            provenance: Default::default(),
        }
    }

    /// Hub connects to A and B both ways; C is reachable from Hub one way only;
    /// D has no links at all.
    fn sample_session() -> Session {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "Hub", 47.10));
        mesh.add_node(node(2, "Alpha", 47.20));
        mesh.add_node(node(3, "Bravo", 47.30));
        mesh.add_node(node(4, "Charlie", 47.40));
        mesh.add_node(node(5, "Delta", 47.50));
        for link in [
            margin_link(1, 2, 25.0),
            margin_link(2, 1, 24.0),
            margin_link(1, 3, 3.0),
            margin_link(3, 1, 2.0),
            margin_link(1, 4, 12.0),
        ] {
            mesh.add_link(link);
        }
        let store = SessionStore::new();
        let id = store.create(None).unwrap();
        store.with_mut(&id, |session| session.mesh = mesh).unwrap();
        let handle = store.handle(&id).unwrap();
        let held = handle.lock().unwrap();
        Session {
            id: held.id.clone(),
            origin: None,
            migrated_on_load: false,
            dirty: false,
            mesh: MeshNetwork::from_state(held.mesh.to_state()),
            solve_generation: 0,
        }
    }

    #[test]
    fn an_unsolved_network_says_to_solve_first() {
        let store = SessionStore::new();
        let id = store.create(None).unwrap();
        let handle = store.handle(&id).unwrap();
        let held = handle.lock().unwrap();
        let empty = Session {
            id: held.id.clone(),
            origin: None,
            migrated_on_load: false,
            dirty: false,
            mesh: MeshNetwork::from_state(held.mesh.to_state()),
            solve_generation: 0,
        };
        let error = describe_links(&empty).unwrap_err();
        assert!(error.contains("solve_links"), "{error}");
    }

    #[test]
    fn the_counts_separate_usable_pairs_from_one_way_ones() {
        let report = describe_links(&sample_session()).unwrap();
        assert_eq!(report.directed_links, 5);
        assert_eq!(report.two_way_pairs, 2);
        assert_eq!(report.one_way_pairs, 1);
    }

    #[test]
    fn the_extremes_are_named_not_just_measured() {
        let report = describe_links(&sample_session()).unwrap();
        let strongest = report.strongest.expect("a strongest link");
        assert!((strongest.fade_margin_db - 25.0).abs() < 1e-9);
        assert_eq!(
            (strongest.from.as_str(), strongest.to.as_str()),
            ("Hub", "Alpha")
        );

        let weakest = report.weakest.expect("a weakest link");
        assert!((weakest.fade_margin_db - 2.0).abs() < 1e-9);
        assert_eq!(weakest.from, "Bravo");

        // Hub to Delta does not exist, so the longest present link is Hub-Bravo.
        let longest = report.longest.expect("a longest link");
        assert!(longest.distance_m > 0.0);
    }

    #[test]
    fn the_margin_spread_is_reported() {
        let report = describe_links(&sample_session()).unwrap();
        assert_eq!(report.margin_min_db, Some(2.0));
        assert_eq!(report.margin_max_db, Some(25.0));
        // Sorted margins are 2, 3, 12, 24, 25; the middle one is 12.
        assert_eq!(report.margin_median_db, Some(12.0));
    }

    #[test]
    fn a_link_that_closes_one_way_is_marked_as_such() {
        let report = describe_links(&sample_session()).unwrap();
        let one_way = report
            .most_marginal
            .iter()
            .chain(report.strongest.iter())
            .find(|link| link.to == "Charlie")
            .expect("the Hub to Charlie link");
        assert!(!one_way.two_way, "Hub to Charlie closes one way only");
    }

    #[test]
    fn the_weakest_links_come_first_because_that_is_where_it_breaks() {
        let report = describe_links(&sample_session()).unwrap();
        let margins: Vec<f64> = report
            .most_marginal
            .iter()
            .map(|link| link.fade_margin_db)
            .collect();
        let mut sorted = margins.clone();
        sorted.sort_by(f64::total_cmp);
        assert_eq!(margins, sorted, "the marginal list must be weakest first");
        assert!((margins[0] - 2.0).abs() < 1e-9);
    }

    #[test]
    fn the_best_connected_node_counts_two_way_neighbours_first() {
        let report = describe_links(&sample_session()).unwrap();
        let best = report.most_connected.first().expect("a ranking");
        assert_eq!(best.name, "Hub");
        // Alpha and Bravo are two-way; Charlie is one-way and must not inflate
        // the count that matters.
        assert_eq!(best.two_way_neighbours, 2);
        assert_eq!(best.any_neighbours, 3);
    }

    #[test]
    fn a_node_with_no_links_is_called_out() {
        let report = describe_links(&sample_session()).unwrap();
        assert_eq!(report.nodes_with_no_links, vec!["Delta".to_string()]);
        assert!(report.summary.contains("no links"), "{}", report.summary);
    }

    #[test]
    fn bands_are_reported_and_sum_to_the_link_count() {
        let report = describe_links(&sample_session()).unwrap();
        let total: usize = report.bands.iter().map(|band| band.links).sum();
        assert_eq!(total, report.directed_links);
        // Empty bands are dropped rather than listed as zero.
        assert!(report.bands.iter().all(|band| band.links > 0));
    }

    #[test]
    fn a_median_averages_the_middle_pair_when_the_count_is_even() {
        assert_eq!(median_of(&[]), None);
        assert_eq!(median_of(&[5.0]), Some(5.0));
        assert_eq!(median_of(&[2.0, 4.0]), Some(3.0));
        assert_eq!(median_of(&[1.0, 2.0, 3.0]), Some(2.0));
    }

    #[test]
    fn hidden_enabled_nodes_are_included_in_link_solve() {
        let mut session = sample_session();
        session.mesh.add_node(crate::graph::models::NodeProfile {
            id: 99,
            name: "Hidden Relay".to_string(),
            enabled: true,
            hidden: true,
            lat: 47.6,
            lon: -122.3,
            antenna_height_agl: Some(20.0),
            ..Default::default()
        });
        let engine = super::super::engine::TestEngine::new();
        let (solve, count) = build_solve(&engine, &session);
        assert!(
            solve.nodes.iter().any(|n| n.id == 99),
            "hidden enabled nodes must be included in link solve"
        );
        assert_eq!(count, solve.nodes.len());
    }
}
