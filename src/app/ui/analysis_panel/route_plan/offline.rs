//! Local, ordered-stop road routing over a prepared OSM car graph.
mod data;

#[cfg(test)]
pub(super) use data::road_extract;
pub(super) use data::{CatalogRegion, Installed, download, fetch_catalog, import, installed};

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::path::Path;
use std::sync::Mutex;

use routx::{Graph, Node};

use super::{CancellationToken, MAX_POINTS, Point, VectorOverlay, build_route, validate_points};
use crate::engine::terrain::haversine_distance_m;

const MAX_SNAP_M: f64 = 250.0;
const MAX_SEARCH_STATES: usize = 1_500_000;
const NO_ROUTE: &str = "No drive connects these points in the installed roads. Move a point, use a larger region, or try online routing.";
const SEARCH_LIMIT: &str =
    "This drive exceeds the local search limit. Try a shorter route or use online routing.";

pub(super) fn exclusive<T>(job: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    static LOCAL_ROADS: Mutex<()> = Mutex::new(());
    let _guard = LOCAL_ROADS
        .try_lock()
        .map_err(|_| "The previous road data job is still finishing. Try again shortly.")?;
    job()
}

pub(super) fn route(
    cache_root: &Path,
    points: &[Point],
    cancel: &CancellationToken,
) -> Result<VectorOverlay, String> {
    validate_points(points)?;
    let (installed, graph) = data::load(cache_root, cancel)?;
    let geometry = resolve(&graph, points, cancel)?;
    let title = format!("Offline drive (OpenStreetMap, {})", installed.name);
    build_route(geometry, "offline-osm-driving", &title, cancel)
}

fn check(cancel: &CancellationToken) -> Result<(), String> {
    cancel.check().map_err(|error| error.to_string())
}

fn resolve(
    graph: &Graph,
    points: &[Point],
    cancel: &CancellationToken,
) -> Result<Vec<Point>, String> {
    let stops = snap(graph, points, cancel)?;
    search(graph, &stops, cancel, MAX_SEARCH_STATES)
}

fn snap(graph: &Graph, points: &[Point], cancel: &CancellationToken) -> Result<Vec<Node>, String> {
    // Sweep once for all waypoints. The latitude filter avoids most distance
    // calculations and spherical distance also works across the date line.
    let mut nearest = vec![(MAX_SNAP_M, None); points.len()];
    for (idx, node) in graph
        .iter()
        .filter(|node| node.id == node.osm_id)
        .enumerate()
    {
        if idx % 1024 == 0 {
            check(cancel)?;
        }
        for (&(lat, lon), (best, closest)) in points.iter().zip(&mut nearest) {
            if (lat - f64::from(node.lat)).abs() > 0.003 {
                continue;
            }
            let distance = haversine_distance_m(lat, lon, f64::from(node.lat), f64::from(node.lon));
            if distance <= MAX_SNAP_M && (closest.is_none() || distance < *best) {
                *best = distance;
                *closest = Some(*node);
            }
        }
    }
    let mut stops: Vec<Node> = Vec::with_capacity(points.len());
    for (index, (_, node)) in nearest.into_iter().enumerate() {
        let name = if index == 0 {
            "Start".into()
        } else if index + 1 == points.len() {
            "Destination".into()
        } else {
            format!("Midpoint {index}")
        };
        let node = node.ok_or_else(|| {
            format!("{name} is more than {MAX_SNAP_M:.0} m from a road node in the installed data. Move the point or install roads for this area.")
        })?;
        if stops.last().is_some_and(|previous| previous.id == node.id) {
            return Err(format!(
                "{name} snaps to the same road node as the previous point. Move the points farther apart."
            ));
        }
        stops.push(node);
    }
    Ok(stops)
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct State {
    node: i64,
    previous_osm: i64,
    next_stop: usize,
}

struct QueueEntry {
    state: State,
    cost: f64,
    estimate: f64,
}

impl PartialEq for QueueEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for QueueEntry {}

impl PartialOrd for QueueEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueueEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        other.estimate.total_cmp(&self.estimate)
    }
}

fn distance(a: &Node, b: &Node) -> f64 {
    // Graph costs use routx's kilometre-based distance.
    f64::from(routx::earth_distance(a.lat, a.lon, b.lat, b.lon))
}

fn search(
    graph: &Graph,
    stops: &[Node],
    cancel: &CancellationToken,
    limit: usize,
) -> Result<Vec<Point>, String> {
    let mut remaining_distance = vec![0.0; stops.len()];
    for index in (1..stops.len()).rev() {
        remaining_distance[index - 1] =
            remaining_distance[index] + distance(&stops[index - 1], &stops[index]);
    }
    let start = State {
        node: stops[0].id,
        previous_osm: 0,
        next_stop: 1,
    };
    let mut visited = HashMap::from([(start, (0.0, None))]);
    let mut queue = BinaryHeap::from([QueueEntry {
        state: start,
        cost: 0.0,
        estimate: remaining_distance[0],
    }]);
    while let Some(QueueEntry { state, cost, .. }) = queue.pop() {
        check(cancel)?;
        if cost > visited[&state].0 {
            continue;
        }
        if state.next_stop == stops.len() {
            return reconstruct(graph, &visited, state, cancel);
        }
        let node = graph.get_node(state.node).ok_or(NO_ROUTE)?;
        for edge in graph.get_edges(state.node) {
            let Some(next) = graph.get_node(edge.to) else {
                continue;
            };
            // Keep the restriction clone and arrival direction, also at stops.
            if next.osm_id == state.previous_osm {
                continue;
            }
            let next_stop =
                state.next_stop + usize::from(next.osm_id == stops[state.next_stop].osm_id);
            let next_state = State {
                node: next.id,
                previous_osm: node.osm_id,
                next_stop,
            };
            let next_cost = cost + f64::from(edge.cost);
            if visited
                .get(&next_state)
                .is_some_and(|(best, _)| next_cost >= *best)
            {
                continue;
            }
            if visited.len() >= limit || queue.len() >= limit {
                return Err(SEARCH_LIMIT.into());
            }
            let estimate = stops.get(next_stop).map_or(0.0, |stop| {
                distance(&next, stop) + remaining_distance[next_stop]
            });
            visited.insert(next_state, (next_cost, Some(state)));
            queue.push(QueueEntry {
                state: next_state,
                cost: next_cost,
                estimate: next_cost + estimate,
            });
        }
    }
    Err(NO_ROUTE.into())
}

fn reconstruct(
    graph: &Graph,
    visited: &HashMap<State, (f64, Option<State>)>,
    mut state: State,
    cancel: &CancellationToken,
) -> Result<Vec<Point>, String> {
    let mut points = Vec::new();
    loop {
        check(cancel)?;
        let node = graph.get_node(state.node).ok_or(NO_ROUTE)?;
        let point = (f64::from(node.lat), f64::from(node.lon));
        if points.last() != Some(&point) {
            if points.len() == MAX_POINTS {
                return Err("The local route has too many points. Try a shorter route.".into());
            }
            points.push(point);
        }
        let Some(previous) = visited[&state].1 else {
            points.reverse();
            return Ok(points);
        };
        state = previous;
    }
}

#[cfg(test)]
mod tests;
