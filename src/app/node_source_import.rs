//! The background worker behind the Node Sources window's import buttons.
//!
//! The UI snapshots every setting into a [`NodeSourceImportJob`] and hands it to
//! [`run`] on a thread, so nothing here touches `RidgeCastApp` or blocks a frame.
//! Progress goes to the shared `logs` (shown in the Importing Nodes window) and
//! to stderr; the merged nodes land in `fetched_nodes` when the job finishes.

use super::{NodeSource, NodeSourceType};
use crate::graph::models::NodeProfile;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Largest source reply read; an oversized or non-UTF-8 body contributes no nodes.
const MAX_SOURCE_BYTES: u64 = 50 * 1024 * 1024;

/// Which nodes a source import keeps and which system profile each role gets.
#[derive(Debug, Clone)]
pub(crate) struct NodeImportFilters {
    /// Comma- or slash-separated region codes; empty disables the region filter.
    pub(crate) regions: String,
    /// Keep nodes inside the viewport snapshot.
    pub(crate) viewport: bool,
    /// Keep nodes within `distance_km` of the viewport snapshot's center.
    pub(crate) distance: bool,
    pub(crate) distance_km: f64,
    /// Keep nodes that name no region when the region filter is on.
    pub(crate) keep_regionless: bool,
    /// `(min_lon, min_lat, max_lon, max_lat)` of the map when the job started.
    pub(crate) visible_bounds: Option<(f64, f64, f64, f64)>,
    /// System profile per role; `"IGNORE"` drops the role and `""` uses the default profile.
    pub(crate) system_repeater: String,
    pub(crate) system_room: String,
    pub(crate) system_companion: String,
    pub(crate) system_sensor: String,
}

/// Everything one import needs, owned so it can move to a worker thread.
pub(crate) struct NodeSourceImportJob {
    pub(crate) sources: Vec<NodeSource>,
    pub(crate) cache_dir: PathBuf,
    /// Re-download even when a cached copy exists.
    pub(crate) force_fetch: bool,
    pub(crate) download_generation: u64,
    pub(crate) filters: NodeImportFilters,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) logs: Arc<Mutex<Vec<String>>>,
    pub(crate) fetched_nodes: Arc<Mutex<Option<NodeSourceImportResult>>>,
}

pub(crate) struct NodeSourceImportResult {
    pub(crate) nodes: Vec<NodeProfile>,
    pub(crate) loaded_sources: usize,
    pub(crate) failed_sources: usize,
    pub(crate) offline_sources: usize,
}

enum SourceLoadFailure {
    Offline,
    Failed,
}

/// Records a progress line for the Importing Nodes window and stderr. A poisoned log
/// lock is recovered rather than skipped, so progress is never silently lost.
fn log(logs: &Mutex<Vec<String>>, message: String) {
    eprintln!("{message}");
    logs.lock().unwrap_or_else(|e| e.into_inner()).push(message);
}

/// Fetches (or loads from cache) every enabled source, filters the nodes, merges them by
/// public key, and publishes the result to `job.fetched_nodes`. Runs on a worker thread.
pub(crate) fn run(job: NodeSourceImportJob) {
    let NodeSourceImportJob {
        sources,
        cache_dir,
        force_fetch,
        download_generation,
        filters,
        cancel,
        logs,
        fetched_nodes,
    } = job;

    if let Err(error) = std::fs::create_dir_all(&cache_dir) {
        log(
            &logs,
            format!(
                "Could not create node-source cache {}: {error}",
                cache_dir.display()
            ),
        );
    }
    let mut joined_nodes: HashMap<String, NodeProfile> = HashMap::new();

    let redirect_cancel = cancel.clone();
    let client = match reqwest::blocking::Client::builder()
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 RidgeCast/0.1")
        .timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 10 {
                attempt.error("Too many node source redirects")
            } else if admit_source_download(download_generation, &redirect_cancel).is_ok() {
                attempt.follow()
            } else {
                attempt.error("Node source redirect stopped by download controls")
            }
        }))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            log(
                &logs,
                format!("Could not initialize the node source downloader: {error}"),
            );
            let failed_sources = sources.iter().filter(|source| source.enabled).count();
            *fetched_nodes.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(NodeSourceImportResult {
                    nodes: Vec::new(),
                    loaded_sources: 0,
                    failed_sources,
                    offline_sources: 0,
                });
            return;
        }
    };
    let regions_set = region_set(&filters.regions);
    let mut loaded_sources = 0;
    let mut failed_sources = 0;
    let mut offline_sources = 0;

    for source in sources {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if !source.enabled {
            continue;
        }
        let json_val = match load_source_json(
            &client,
            &source,
            &cache_dir,
            force_fetch,
            &logs,
            download_generation,
            &cancel,
        ) {
            Ok(json) => json,
            Err(SourceLoadFailure::Offline) => {
                offline_sources += 1;
                continue;
            }
            Err(SourceLoadFailure::Failed) => {
                failed_sources += 1;
                continue;
            }
        };
        match source.source_type {
            NodeSourceType::LetsMeshApi | NodeSourceType::CoreScopeApi => {
                let nodes_array = json_val
                    .get("nodes")
                    .and_then(|v| v.as_array())
                    .or_else(|| json_val.as_array());
                let Some(nodes) = nodes_array else {
                    failed_sources += 1;
                    log(
                        &logs,
                        format!("Failed to find nodes array in JSON from {}", source.name),
                    );
                    continue;
                };
                loaded_sources += 1;
                let mut new_nodes = 0;
                for node in nodes {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Some((key, profile)) = node_from_json(node, &filters, &regions_set)
                        && joined_nodes.insert(key, profile).is_none()
                    {
                        new_nodes += 1;
                    }
                }
                log(
                    &logs,
                    format!(
                        "Successfully imported {} nodes from {}.",
                        new_nodes, source.name
                    ),
                );
            }
        }
    }

    let node_list: Vec<NodeProfile> = joined_nodes.into_values().collect();
    log(
        &logs,
        format!(
            "Import complete. Merged {} total unique nodes.",
            node_list.len()
        ),
    );
    if !cancel.load(Ordering::Relaxed) {
        *fetched_nodes.lock().unwrap_or_else(|e| e.into_inner()) = Some(NodeSourceImportResult {
            nodes: node_list,
            loaded_sources,
            failed_sources,
            offline_sources,
        });
    }
}

/// Returns the source's JSON from the cache or the network, or `None` when this source
/// should contribute nothing (offline, fetch failure, unreadable or oversized body).
fn load_source_json(
    client: &reqwest::blocking::Client,
    source: &NodeSource,
    cache_dir: &std::path::Path,
    force_fetch: bool,
    logs: &Mutex<Vec<String>>,
    download_generation: u64,
    cancel: &AtomicBool,
) -> Result<Value, SourceLoadFailure> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    source.url.hash(&mut hasher);
    let hash = hasher.finish();

    let domain = crate::app::ui::windows::cache_name_fragment(&source.url);
    // The hash of the full URL makes the name unique; the host fragment is only a label
    // for people browsing the cache.
    let cache_filename = format!("{}_{}.json", domain, hash);
    let cache_path = cache_dir.join(&cache_filename);

    if !force_fetch && cache_path.exists() {
        log(
            logs,
            format!("Loading cached data from {}...", cache_filename),
        );
        let start_time_read = std::time::Instant::now();
        if let Ok(data) = std::fs::read_to_string(&cache_path) {
            eprintln!(
                "[Timing] Loaded cached node source data from {:?} (took {} ms)",
                cache_filename,
                start_time_read.elapsed().as_millis()
            );
            if let Ok(parsed) = serde_json::from_str::<Value>(&data) {
                return Ok(parsed);
            }
        }
    }

    let request = client.get(&source.url);
    let start_time_dl = std::time::Instant::now();
    if let Err(reason) = admit_source_download(download_generation, cancel) {
        let message = match reason {
            SourceLoadFailure::Offline => "Work Offline is enabled",
            SourceLoadFailure::Failed => "the download was canceled",
        };
        log(logs, format!("Skipping {} because {message}.", source.name));
        return Err(reason);
    }
    let resp = match request
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
    {
        Ok(resp) => resp,
        Err(e) => {
            log(logs, format!("Failed to fetch {}: {}", source.name, e));
            return Err(SourceLoadFailure::Failed);
        }
    };
    eprintln!(
        "[Timing] Downloaded node source data from {} (took {} ms)",
        source.url,
        start_time_dl.elapsed().as_millis()
    );
    use std::io::Read;
    let mut data = String::new();
    // Read one byte past the limit to distinguish a complete reply from a truncation.
    if resp
        .take(MAX_SOURCE_BYTES + 1)
        .read_to_string(&mut data)
        .is_err()
        || data.len() as u64 > MAX_SOURCE_BYTES
    {
        log(
            logs,
            format!("Unreadable or oversized node data from {}.", source.name),
        );
        return Err(SourceLoadFailure::Failed);
    }
    let Ok(parsed) = serde_json::from_str::<Value>(&data) else {
        log(logs, format!("Failed to parse JSON from {}", source.name));
        return Err(SourceLoadFailure::Failed);
    };
    let start_time_write = std::time::Instant::now();
    let _ = std::fs::write(&cache_path, &data);
    eprintln!(
        "[Timing] Cached node source data to {:?} (took {} ms)",
        cache_filename,
        start_time_write.elapsed().as_millis()
    );
    Ok(parsed)
}

fn admit_source_download(generation: u64, cancel: &AtomicBool) -> Result<(), SourceLoadFailure> {
    use crate::engine::download_tracker::{DownloadAdmission, poll_download_start};
    while !cancel.load(Ordering::Relaxed) {
        match poll_download_start(generation) {
            DownloadAdmission::Ready(_) => return Ok(()),
            DownloadAdmission::Offline => return Err(SourceLoadFailure::Offline),
            DownloadAdmission::Canceled => break,
            DownloadAdmission::Wait => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
    Err(SourceLoadFailure::Failed)
}

/// Upper-cased, trimmed region codes from a comma- or slash-separated list.
fn region_set(list: &str) -> HashSet<String> {
    list.split([',', '/'])
        .map(|s| s.trim().to_uppercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// First of `paths` that holds a string, where each path is a chain of object keys.
fn first_str<'a>(node: &'a Value, paths: &[&[&str]]) -> Option<&'a str> {
    paths.iter().find_map(|path| {
        path.iter()
            .try_fold(node, |value, key| value.get(*key))
            .and_then(|v| v.as_str())
    })
}

/// First of `paths` that holds a finite number.
fn first_f64(node: &Value, paths: &[&[&str]]) -> Option<f64> {
    paths
        .iter()
        .find_map(|path| {
            path.iter()
                .try_fold(node, |value, key| value.get(*key))
                .and_then(|v| v.as_f64())
        })
        .filter(|v| v.is_finite())
}

/// Reads a node's position. Feeds that omit or null a coordinate give `None`, so a node
/// with no location is dropped; one at latitude *or* longitude 0 is kept. Exactly (0, 0) is
/// also treated as missing: mesh map feeds report it for nodes that never shared a position,
/// and no real site sits at that point in the Gulf of Guinea. Out-of-range values are treated
/// as missing rather than passed on to map code.
fn node_position(node: &Value) -> Option<(f64, f64)> {
    let lat = first_f64(node, &[&["lat"], &["latitude"], &["location", "latitude"]])?;
    let lon = first_f64(
        node,
        &[&["lon"], &["longitude"], &["location", "longitude"]],
    )?;
    let placeholder = lat == 0.0 && lon == 0.0;
    (!placeholder && (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon))
        .then_some((lat, lon))
}

/// Builds the profile for one JSON node, or `None` when it has no location, its role is
/// ignored, or it fails the filters. The key is the public key used to merge sources.
fn node_from_json(
    node: &Value,
    filters: &NodeImportFilters,
    regions_set: &HashSet<String>,
) -> Option<(String, NodeProfile)> {
    let pub_key =
        first_str(node, &[&["public_key"], &["id"], &["user", "id"]]).unwrap_or("unknown");
    let name = first_str(
        node,
        &[
            &["longName"],
            &["name"],
            &["user", "longName"],
            &["user", "name"],
        ],
    )
    .unwrap_or(pub_key);

    let (lat, lon) = node_position(node)?;

    let role_val = node
        .get("role")
        .or_else(|| node.get("user").and_then(|u| u.get("role")));
    // Some feeds report a numeric role (2-4 repeater-like, 6 sensor); other numbers fall
    // through to an unmatched string and are ignored.
    let role_str = role_val
        .and_then(|v| v.as_str())
        .map(|s| s.to_uppercase())
        .unwrap_or_else(|| {
            if let Some(num) = role_val.and_then(|v| v.as_i64()) {
                match num {
                    2..=4 => "REPEATER".to_string(),
                    6 => "SENSOR".to_string(),
                    _ => num.to_string(),
                }
            } else {
                "UNKNOWN".to_string()
            }
        });

    let target_system = if role_str.contains("REPEATER") || role_str.contains("ROUTER") {
        &filters.system_repeater
    } else if role_str.contains("ROOM") {
        &filters.system_room
    } else if role_str.contains("COMPANION") {
        &filters.system_companion
    } else if role_str.contains("SENSOR") {
        &filters.system_sensor
    } else {
        "IGNORE"
    };
    if target_system == "IGNORE" {
        return None;
    }

    if !passes_filters(node, lat, lon, filters, regions_set) {
        return None;
    }

    let profile = NodeProfile {
        id: crate::graph::models::deterministic_id(pub_key),
        name: name.to_string(),
        lat,
        lon,
        system_id: if target_system.is_empty() {
            None
        } else {
            Some(target_system.to_string())
        },
        ..Default::default()
    };
    Some((pub_key.to_string(), profile))
}

/// Filters are ORed: a node is kept if any enabled filter matches, and always kept when none
/// is enabled. "Within" is measured from the centre of the viewport snapshot.
fn passes_filters(
    node: &Value,
    lat: f64,
    lon: f64,
    filters: &NodeImportFilters,
    regions_set: &HashSet<String>,
) -> bool {
    let check_regions = !regions_set.is_empty();
    let check_viewport = filters.viewport && filters.visible_bounds.is_some();
    let check_distance = filters.distance && filters.visible_bounds.is_some();
    if !(check_regions || check_viewport || check_distance) {
        return true;
    }

    if check_viewport
        && let Some((min_lon, min_lat, max_lon, max_lat)) = filters.visible_bounds
        && lat >= min_lat
        && lat <= max_lat
        && lon >= min_lon
        && lon <= max_lon
    {
        return true;
    }

    if check_distance && let Some((min_lon, min_lat, max_lon, max_lat)) = filters.visible_bounds {
        let c_lat = (min_lat + max_lat) / 2.0;
        let c_lon = (min_lon + max_lon) / 2.0;
        let dist = crate::engine::terrain::haversine_distance_m(lat, lon, c_lat, c_lon) / 1000.0;
        if dist <= filters.distance_km {
            return true;
        }
    }

    if check_regions {
        let node_regions = first_str(node, &[&["region"], &["user", "region"]])
            .unwrap_or("")
            .to_uppercase();
        if node_regions.is_empty() {
            if filters.keep_regionless {
                return true;
            }
        } else if regions_set
            .intersection(&region_set(&node_regions))
            .next()
            .is_some()
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn filters() -> NodeImportFilters {
        NodeImportFilters {
            regions: String::new(),
            viewport: false,
            distance: false,
            distance_km: 0.0,
            keep_regionless: true,
            visible_bounds: None,
            system_repeater: String::new(),
            system_room: "IGNORE".into(),
            system_companion: "IGNORE".into(),
            system_sensor: "IGNORE".into(),
        }
    }

    #[test]
    fn missing_or_placeholder_coordinates_drop_the_node_but_a_zero_axis_is_kept() {
        let none = HashSet::new();
        let f = filters();
        let at = |lat: Value, lon: Value| {
            node_from_json(
                &json!({"public_key": "a", "role": "repeater", "lat": lat, "lon": lon}),
                &f,
                &none,
            )
        };
        assert!(
            at(json!(0.0), json!(0.0)).is_none(),
            "0,0 is the feeds' no-position marker"
        );
        assert!(at(json!(0.0), json!(12.5)).is_some());
        assert!(at(Value::Null, json!(12.5)).is_none(), "null latitude");
        assert!(at(json!(12.5), Value::Null).is_none(), "null longitude");
        assert!(at(json!(95.0), json!(10.0)).is_none(), "out of range");
        assert!(
            node_from_json(&json!({"public_key": "a", "role": "repeater"}), &f, &none).is_none(),
            "no coordinate keys at all"
        );
    }

    #[test]
    fn nested_location_and_numeric_role_are_understood() {
        let none = HashSet::new();
        let (key, profile) = node_from_json(
            &json!({"id": "k", "name": "N", "role": 2, "location": {"latitude": 1.5, "longitude": -2.5}}),
            &filters(),
            &none,
        )
        .expect("numeric role 2 is a repeater");
        assert_eq!(key, "k");
        assert_eq!((profile.lat, profile.lon), (1.5, -2.5));
        assert!(profile.system_id.is_none());
        assert!(
            node_from_json(
                &json!({"id": "k", "role": "ROOM", "lat": 1.0, "lon": 1.0}),
                &filters(),
                &none
            )
            .is_none(),
            "ignored role"
        );
    }

    #[test]
    fn region_filter_keeps_matches_and_regionless_by_setting() {
        let mut f = filters();
        f.regions = "pnw, sea".into();
        let regions = region_set(&f.regions);
        let node = |region: Option<&str>| {
            let mut v = json!({"id": "k", "role": "repeater", "lat": 1.0, "lon": 1.0});
            if let Some(r) = region {
                v["region"] = json!(r);
            }
            v
        };
        assert!(node_from_json(&node(Some("sea/xyz")), &f, &regions).is_some());
        assert!(node_from_json(&node(Some("zzz")), &f, &regions).is_none());
        assert!(node_from_json(&node(None), &f, &regions).is_some());
        f.keep_regionless = false;
        assert!(node_from_json(&node(None), &f, &regions).is_none());
    }
}
