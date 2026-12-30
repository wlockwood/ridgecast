//! Open networks, held in memory and addressed by handle.
//!
//! A [`Session`] is one network a caller is working on. Three rules shape this
//! module, and the automation contract depends on all three:
//!
//! 1. **Nothing is opened implicitly.** There is no equivalent of the desktop
//!    application's startup path, which reopens the network the previous run
//!    had open. A caller names a file or gets an empty network.
//! 2. **Nothing is written implicitly.** Mutating a session changes memory only.
//!    Reaching disk takes an explicit save to an explicit path.
//! 3. **The origin is remembered but not privileged.** A session knows the file
//!    it came from so a caller can be told what it is working on, but saving
//!    still requires that path to be named again.

use crate::graph::models::{NodeId, NodeProfile, SystemProfile};
use crate::graph::routing::MeshNetwork;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Handle for an open network. Opaque on purpose: callers should not construct
/// one or infer anything from its value.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct SessionId(String);

impl SessionId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Rebuilds a handle from a string a client is handing back.
    ///
    /// The type is opaque so that nothing *infers* anything from the value, but
    /// a client necessarily returns handles as plain strings, and they have to
    /// be turned back into one somewhere. Doing it here, by name, beats the
    /// round-trip through Serde it replaces: that could only ever fail if this
    /// type stopped being a plain string, and the call site expressed that with
    /// an `unreachable!` — a panic waiting for a future validating
    /// `Deserialize`. An unknown handle is then rejected by lookup, which is
    /// where a "no such handle" error belongs.
    pub fn from_client_string(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// One open network plus where it came from.
pub struct Session {
    pub id: SessionId,
    /// The file this network was read from, or written to most recently. `None`
    /// for a network created in memory that has never been saved.
    pub origin: Option<PathBuf>,
    /// Whether legacy string node IDs were migrated when this network loaded.
    /// Worth surfacing: saving writes the migrated form.
    pub migrated_on_load: bool,
    /// Whether the network has changed since it was opened or last saved.
    pub dirty: bool,
    pub mesh: MeshNetwork,
    /// Generation counter for link solves to reject obsolete or superseded results.
    pub solve_generation: u64,
}

impl Session {
    /// A short, stable description of the network, for a caller deciding what to
    /// do next without pulling the whole node list.
    pub fn summary(&self) -> NetworkSummary {
        let mut enabled = 0usize;
        let mut hidden = 0usize;
        let mut backbone = 0usize;
        let mut min_lat = f64::INFINITY;
        let mut max_lat = f64::NEG_INFINITY;
        let mut min_lon = f64::INFINITY;
        let mut max_lon = f64::NEG_INFINITY;
        let mut count = 0usize;
        for node in self.mesh.nodes() {
            count += 1;
            if node.enabled {
                enabled += 1;
            }
            if node.hidden {
                hidden += 1;
            }
            if node.is_backbone {
                backbone += 1;
            }
            min_lat = min_lat.min(node.lat);
            max_lat = max_lat.max(node.lat);
            min_lon = min_lon.min(node.lon);
            max_lon = max_lon.max(node.lon);
        }
        NetworkSummary {
            session_id: self.id.clone(),
            origin: self.origin.clone(),
            dirty: self.dirty,
            migrated_on_load: self.migrated_on_load,
            node_count: count,
            enabled_node_count: enabled,
            hidden_node_count: hidden,
            backbone_node_count: backbone,
            link_count: self.mesh.links().count(),
            system_count: self.mesh.systems.len(),
            frequency_mhz: self.mesh.frequency_mhz,
            coverage_range_m: self.mesh.config.coverage_range_m,
            coverage_hex_resolution_m: self.mesh.config.coverage_hex_resolution_m,
            bounds: (count > 0).then_some(Bounds {
                min_lat,
                min_lon,
                max_lat,
                max_lon,
            }),
        }
    }
}

/// A geographic extent, west/south/east/north.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Bounds {
    pub min_lat: f64,
    pub min_lon: f64,
    pub max_lat: f64,
    pub max_lon: f64,
}

impl Bounds {
    /// In the `(min_lon, min_lat, max_lon, max_lat)` order the engine uses.
    pub fn as_engine_tuple(&self) -> (f64, f64, f64, f64) {
        (self.min_lon, self.min_lat, self.max_lon, self.max_lat)
    }

    /// A box of `radius_m` around a point, clamped to the globe.
    ///
    /// Uses a flat 111.32 km per degree of latitude and widens longitude by
    /// `1/cos(lat)`, floored at a 0.01 cosine so the span stays finite near the poles.
    /// Boxes never wrap: near the antimeridian the box is cut off at +/-180, so it stays
    /// valid (see `validate`) and covers the near side of the line only.
    pub fn around(lat: f64, lon: f64, radius_m: f64) -> Self {
        let lat_span = radius_m / 111_320.0;
        let lon_span = radius_m / (111_320.0 * lat.to_radians().cos().abs().max(0.01));
        Self {
            min_lat: (lat - lat_span).max(-90.0),
            max_lat: (lat + lat_span).min(90.0),
            min_lon: (lon - lon_span).max(-180.0),
            max_lon: (lon + lon_span).min(180.0),
        }
    }

    /// The midpoint as `(lat, lon)`. Boxes never cross the antimeridian (see `around` and
    /// `validate`), so a plain average is the true center.
    pub fn center(&self) -> (f64, f64) {
        (
            (self.min_lat + self.max_lat) / 2.0,
            (self.min_lon + self.max_lon) / 2.0,
        )
    }

    /// Rejects a box that is inverted, degenerate, or off the globe, so a
    /// mistyped extent fails at the edge instead of scanning nothing.
    pub fn validate(&self) -> Result<(), String> {
        if !(self.min_lat.is_finite()
            && self.max_lat.is_finite()
            && self.min_lon.is_finite()
            && self.max_lon.is_finite())
        {
            return Err("bounds must be finite numbers".to_string());
        }
        if self.min_lat >= self.max_lat {
            return Err("bounds min_lat must be south of max_lat".to_string());
        }
        if self.min_lon >= self.max_lon {
            return Err("bounds min_lon must be west of max_lon".to_string());
        }
        if self.min_lat < -90.0 || self.max_lat > 90.0 {
            return Err("bounds latitudes must lie within -90..90".to_string());
        }
        if self.min_lon < -180.0 || self.max_lon > 180.0 {
            return Err("bounds longitudes must lie within -180..180".to_string());
        }
        Ok(())
    }
}

/// What a caller is told about an open network.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct NetworkSummary {
    pub session_id: SessionId,
    pub origin: Option<PathBuf>,
    pub dirty: bool,
    pub migrated_on_load: bool,
    pub node_count: usize,
    pub enabled_node_count: usize,
    pub hidden_node_count: usize,
    pub backbone_node_count: usize,
    pub link_count: usize,
    pub system_count: usize,
    pub frequency_mhz: f64,
    pub coverage_range_m: f64,
    pub coverage_hex_resolution_m: f64,
    /// The extent the nodes span, or `None` for an empty network.
    pub bounds: Option<Bounds>,
}

/// How many networks may be open at once.
///
/// Every session holds a whole network in memory and nothing evicts one, so
/// without a ceiling a caller that never closes anything grows the process
/// until it fails. Real work uses a handful.
pub const MAX_SESSIONS: usize = 32;

/// Open networks by handle. Each is behind its own lock so one slow read does
/// not block work on a different network.
///
/// Lock order: the store lock is only held to look up or clone an `Arc`, except in
/// `SessionStore::list`, which takes session locks while holding it. Nothing takes the
/// store lock while holding a session lock, so that nesting cannot deadlock.
type SessionMap = HashMap<SessionId, Arc<Mutex<Session>>>;

/// The set of networks a caller currently has open.
#[derive(Default)]
pub struct SessionStore {
    sessions: Mutex<SessionMap>,
    next: AtomicU64,
}

impl SessionStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn mint_id(&self, label: &str) -> SessionId {
        let ordinal = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        SessionId(format!("{label}-{ordinal}"))
    }

    fn insert(&self, session: Session) -> Result<SessionId, String> {
        let id = session.id.clone();
        let mut sessions = self.lock_store()?;
        if sessions.len() >= MAX_SESSIONS {
            return Err(format!(
                "{MAX_SESSIONS} networks are already open. Close one with close_session before \
                 opening or creating another."
            ));
        }
        sessions.insert(id.clone(), Arc::new(Mutex::new(session)));
        Ok(id)
    }

    fn lock_store(&self) -> Result<MutexGuard<'_, SessionMap>, String> {
        self.sessions
            .lock()
            .map_err(|_| "the session store is poisoned; restart the server".to_string())
    }

    /// Opens a network file. Nothing else in this module reads from disk.
    pub fn open(&self, path: &Path) -> Result<SessionId, String> {
        self.open_cancellable(path, &crate::analysis::jobs::CancellationToken::new())
    }

    /// Propagate job cancellation to file loading and reference resolution.
    pub fn open_cancellable(
        &self,
        path: &Path,
        token: &crate::analysis::jobs::CancellationToken,
    ) -> Result<SessionId, String> {
        let (mesh, migrated) =
            crate::network_file::read_network_file_cancellable(path, token.flag())?;
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(sanitize_label)
            .filter(|stem| !stem.is_empty())
            .unwrap_or_else(|| "network".to_string());
        let id = self.mint_id(&stem);
        self.insert(Session {
            id,
            origin: Some(path.to_path_buf()),
            migrated_on_load: migrated,
            dirty: false,
            mesh,
            solve_generation: 0,
        })
    }

    /// Creates an empty network held only in memory.
    pub fn create(&self, frequency_mhz: Option<f64>) -> Result<SessionId, String> {
        let mut mesh = MeshNetwork::new();
        if let Some(frequency) = frequency_mhz {
            if !(1.0..=6000.0).contains(&frequency) {
                return Err(format!(
                    "frequency_mhz must lie within 1..6000; got {frequency}"
                ));
            }
            mesh.frequency_mhz = frequency;
        }
        let id = self.mint_id("new");
        self.insert(Session {
            id,
            origin: None,
            migrated_on_load: false,
            dirty: true,
            mesh,
            solve_generation: 0,
        })
    }

    /// Registers a network assembled in memory, such as an import, as a new unsaved session.
    pub fn create_from_mesh(&self, label: &str, mesh: MeshNetwork) -> Result<SessionId, String> {
        let id = self.mint_id(label);
        self.insert(Session {
            id,
            origin: None,
            migrated_on_load: false,
            dirty: true,
            mesh,
            solve_generation: 0,
        })
    }

    /// The handle for a session, for callers that need to hold the lock
    /// themselves across several reads.
    pub fn handle(&self, id: &SessionId) -> Result<Arc<Mutex<Session>>, String> {
        self.lock_store()?
            .get(id)
            .cloned()
            .ok_or_else(|| unknown_session(id))
    }

    /// Check and publish a prepared result without waiting for the session
    /// registry or its contents. Keep close and edits excluded until commit.
    /// The caller may already hold the job lock. Never wait on another job.
    pub(super) fn try_publish<T>(
        &self,
        id: &SessionId,
        publish: impl FnOnce(&Session) -> Result<T, String>,
    ) -> Result<T, String> {
        let sessions = self
            .sessions
            .try_lock()
            .map_err(|_| "Session list busy. Retry the operation.")?;
        let session = sessions
            .get(id)
            .ok_or_else(|| unknown_session(id))?
            .try_lock()
            .map_err(|_| "Session busy. Retry the operation.")?;
        publish(&session)
    }

    /// Reads from a session under its lock.
    pub fn with<T>(&self, id: &SessionId, read: impl FnOnce(&Session) -> T) -> Result<T, String> {
        let handle = self.handle(id)?;
        let session = handle.lock().map_err(|_| poisoned_session(id))?;
        Ok(read(&session))
    }

    /// Mutates a session under its lock, marking it dirty.
    ///
    /// Marking happens unconditionally rather than by comparing before and
    /// after: a false "unsaved changes" is harmless, whereas a missed one
    /// invites a caller to discard real work.
    pub fn with_mut<T>(
        &self,
        id: &SessionId,
        change: impl FnOnce(&mut Session) -> T,
    ) -> Result<T, String> {
        let handle = self.handle(id)?;
        let mut session = handle.lock().map_err(|_| poisoned_session(id))?;
        let outcome = change(&mut session);
        session.dirty = true;
        Ok(outcome)
    }

    /// Writes a session to `path`.
    ///
    /// Refuses to replace an existing file unless `overwrite` is set. That is
    /// the whole point: an automated caller that guesses a filename should not
    /// be able to destroy a network by accident.
    pub fn save(&self, id: &SessionId, path: &Path, overwrite: bool) -> Result<PathBuf, String> {
        let handle = self.handle(id)?;
        let mut session = handle.lock().map_err(|_| poisoned_session(id))?;
        crate::network_file::write_network_file_with_overwrite(
            path,
            &session.mesh.to_state(),
            overwrite,
        )?;
        session.origin = Some(path.to_path_buf());
        session.dirty = false;
        Ok(path.to_path_buf())
    }

    /// Drops a session. Unsaved changes are lost, so this reports whether there
    /// were any rather than refusing.
    pub fn close(&self, id: &SessionId) -> Result<bool, String> {
        let removed = self
            .lock_store()?
            .remove(id)
            .ok_or_else(|| unknown_session(id))?;
        let dirty = removed.lock().map(|session| session.dirty).unwrap_or(false);
        Ok(dirty)
    }

    /// Every open session, oldest handle first.
    pub fn list(&self) -> Result<Vec<NetworkSummary>, String> {
        let sessions = self.lock_store()?;
        let mut summaries: Vec<_> = sessions
            .values()
            .filter_map(|handle| handle.lock().ok().map(|session| session.summary()))
            .collect();
        summaries.sort_by(|left, right| left.session_id.cmp(&right.session_id));
        Ok(summaries)
    }

    /// Resolves a node by ID, name, or shortname.
    ///
    /// Callers are driven by language models working from a person's words, so a
    /// node is far more likely to arrive as "Phinney Ridge" than as `7`. An
    /// ambiguous name is an error naming the candidates rather than a guess.
    pub fn resolve_node(&self, id: &SessionId, reference: &str) -> Result<NodeId, String> {
        self.with(id, |session| resolve_node_in(&session.mesh, reference))?
    }
}

/// Finds a node by numeric ID, exact name, shortname, or unique case-insensitive
/// name match, in that order.
pub fn resolve_node_in(mesh: &MeshNetwork, reference: &str) -> Result<NodeId, String> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return Err("a node reference cannot be empty".to_string());
    }
    if let Ok(id) = trimmed.parse::<NodeId>() {
        if mesh.get_node(id).is_some() {
            return Ok(id);
        }
        return Err(format!("no node has ID {id}"));
    }
    let exact: Vec<&NodeProfile> = mesh
        .nodes()
        .filter(|node| node.name == trimmed || node.shortname.as_deref() == Some(trimmed))
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0].id);
    }
    if exact.len() > 1 {
        return Err(ambiguous(trimmed, &exact));
    }
    let loose: Vec<&NodeProfile> = mesh
        .nodes()
        .filter(|node| {
            node.name.eq_ignore_ascii_case(trimmed)
                || node
                    .shortname
                    .as_deref()
                    .is_some_and(|short| short.eq_ignore_ascii_case(trimmed))
        })
        .collect();
    match loose.len() {
        1 => Ok(loose[0].id),
        0 => Err(format!(
            "no node matches {trimmed:?}. Use describe_network to list the nodes in this session."
        )),
        _ => Err(ambiguous(trimmed, &loose)),
    }
}

fn ambiguous(reference: &str, candidates: &[&NodeProfile]) -> String {
    let named: Vec<String> = candidates
        .iter()
        .take(8)
        .map(|node| format!("{} (ID {})", node.name, node.id))
        .collect();
    format!(
        "{reference:?} matches {} nodes: {}. Use the numeric ID instead.",
        candidates.len(),
        named.join(", ")
    )
}

/// Finds a system profile by ID or name, the same way [`resolve_node_in`] finds
/// a node and for the same reason.
pub fn resolve_system_in(mesh: &MeshNetwork, reference: &str) -> Result<String, String> {
    let trimmed = reference.trim();
    if mesh.system_for_selection(trimmed).is_some() {
        return Ok(trimmed.to_string());
    }
    let matches: Vec<&SystemProfile> = mesh
        .available_systems()
        .into_iter()
        .filter(|system| system.name.eq_ignore_ascii_case(trimmed))
        .collect();
    match matches.len() {
        1 => Ok(matches[0].id.clone()),
        0 => Err(format!(
            "no system profile matches {trimmed:?}. Use list_systems to see network and built-in profiles."
        )),
        _ => Err(format!(
            "{trimmed:?} matches {} system profiles. Use the system ID instead.",
            matches.len()
        )),
    }
}

fn unknown_session(id: &SessionId) -> String {
    format!(
        "no open session {id}. Use list_sessions to see what is open, or open_network to load a file."
    )
}

fn poisoned_session(id: &SessionId) -> String {
    format!("session {id} is poisoned after a failed operation; close and reopen it")
}

/// Keeps a session handle readable and safe to embed in a message.
fn sanitize_label(stem: &str) -> String {
    stem.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: NodeId, name: &str) -> NodeProfile {
        NodeProfile {
            id,
            name: name.to_string(),
            lat: 47.5,
            lon: -122.0,
            ..NodeProfile::default()
        }
    }

    #[test]
    fn a_new_session_is_empty_and_unsaved() {
        let store = SessionStore::new();
        let id = store.create(None).unwrap();
        let summary = store.with(&id, |session| session.summary()).unwrap();
        assert_eq!(summary.node_count, 0);
        assert!(summary.origin.is_none());
        assert!(summary.bounds.is_none());
        assert!(summary.dirty);
    }

    #[test]
    fn saving_refuses_to_replace_a_file_unless_told_to() {
        let directory = std::env::temp_dir().join(format!(
            "ridgecast_session_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("net.json");

        let store = SessionStore::new();
        let id = store.create(None).unwrap();
        store.save(&id, &path, false).unwrap();

        let error = store.save(&id, &path, false).unwrap_err();
        assert!(error.contains("already exists"), "{error}");
        store.save(&id, &path, true).unwrap();

        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn no_overwrite_save_preserves_a_file_created_while_the_write_is_staged() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("net.json");
        assert_staged_no_overwrite_refuses(&path, |path| {
            std::fs::write(path, b"keep the other writer's file").unwrap();
        });
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"keep the other writer's file"
        );
    }

    #[test]
    fn no_overwrite_save_refuses_a_directory_created_while_the_write_is_staged() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("net.json");
        assert_staged_no_overwrite_refuses(&path, |path| std::fs::create_dir(path).unwrap());
        assert!(path.is_dir());
    }

    fn assert_staged_no_overwrite_refuses(path: &Path, create_destination: impl FnOnce(&Path)) {
        let directory = path.parent().unwrap();
        let store = SessionStore::new();
        let id = store.create(None).unwrap();
        std::thread::scope(|scope| {
            let lock = std::fs::File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(directory.join("net.json.ridgecast.lock"))
                .unwrap();
            lock.lock().unwrap();
            let writer = scope.spawn(|| store.save(&id, path, false));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::fs::read_dir(directory).unwrap().count() == 1 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "write was never staged"
                );
                std::thread::yield_now();
            }
            create_destination(path);
            drop(lock);
            let error = writer.join().unwrap().unwrap_err();
            assert!(error.contains("already exists"), "{error}");
        });
        let summary = store.with(&id, |session| session.summary()).unwrap();
        assert!(summary.dirty);
        assert!(summary.origin.is_none());
    }

    #[test]
    fn saving_clears_the_unsaved_flag_and_records_the_path() {
        let directory = std::env::temp_dir().join(format!(
            "ridgecast_session_save_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("saved.yaml");

        let store = SessionStore::new();
        let id = store.create(None).unwrap();
        store.save(&id, &path, false).unwrap();
        let summary = store.with(&id, |session| session.summary()).unwrap();
        assert!(!summary.dirty);
        assert_eq!(summary.origin.as_deref(), Some(path.as_path()));

        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_change_marks_the_session_unsaved() {
        let store = SessionStore::new();
        let id = store.create(None).unwrap();
        let directory = std::env::temp_dir().join(format!(
            "ridgecast_session_dirty_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("dirty.json");
        store.save(&id, &path, false).unwrap();

        store
            .with_mut(&id, |session| session.mesh.add_node(node(1, "Ridge")))
            .unwrap();
        assert!(store.with(&id, |session| session.dirty).unwrap());

        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_node_resolves_by_id_name_or_shortname() {
        let mut mesh = MeshNetwork::new();
        let mut ridge = node(4, "Phinney Ridge");
        ridge.shortname = Some("PHR".to_string());
        mesh.add_node(ridge);

        assert_eq!(resolve_node_in(&mesh, "4").unwrap(), 4);
        assert_eq!(resolve_node_in(&mesh, "Phinney Ridge").unwrap(), 4);
        assert_eq!(resolve_node_in(&mesh, "phinney ridge").unwrap(), 4);
        assert_eq!(resolve_node_in(&mesh, "PHR").unwrap(), 4);
    }

    #[test]
    fn an_ambiguous_name_names_the_candidates_rather_than_guessing() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "Repeater"));
        mesh.add_node(node(2, "Repeater"));
        let error = resolve_node_in(&mesh, "Repeater").unwrap_err();
        assert!(error.contains("ID 1"), "{error}");
        assert!(error.contains("ID 2"), "{error}");
    }

    #[test]
    fn an_unknown_node_says_how_to_find_the_real_ones() {
        let mesh = MeshNetwork::new();
        let error = resolve_node_in(&mesh, "Nowhere").unwrap_err();
        assert!(error.contains("describe_network"), "{error}");
    }

    #[test]
    fn a_missing_id_in_a_numeric_reference_is_not_treated_as_a_name() {
        let mesh = MeshNetwork::new();
        let error = resolve_node_in(&mesh, "9").unwrap_err();
        assert!(error.contains("no node has ID 9"), "{error}");
    }

    #[test]
    fn an_inverted_or_off_globe_extent_is_rejected() {
        let inverted = Bounds {
            min_lat: 48.0,
            min_lon: -122.0,
            max_lat: 47.0,
            max_lon: -121.0,
        };
        assert!(inverted.validate().is_err());

        let off_globe = Bounds {
            min_lat: -91.0,
            min_lon: -122.0,
            max_lat: 47.0,
            max_lon: -121.0,
        };
        assert!(off_globe.validate().is_err());

        let near_line = Bounds::around(10.0, 179.99, 50_000.0);
        assert!(near_line.validate().is_ok(), "{near_line:?}");
        assert_eq!(near_line.max_lon, 180.0);
        let sane = Bounds::around(47.5, -122.0, 5_000.0);
        sane.validate().unwrap();
    }

    #[test]
    fn a_box_around_a_point_is_centered_on_it() {
        let bounds = Bounds::around(47.5, -122.0, 10_000.0);
        let (lat, lon) = bounds.center();
        assert!((lat - 47.5).abs() < 1e-9, "{lat}");
        assert!((lon + 122.0).abs() < 1e-9, "{lon}");
    }

    #[test]
    fn closing_a_session_reports_unsaved_work_and_forgets_it() {
        let store = SessionStore::new();
        let id = store.create(None).unwrap();
        assert!(store.close(&id).unwrap());
        assert!(store.handle(&id).is_err());
    }

    #[test]
    fn the_number_of_open_sessions_is_capped_and_closing_one_frees_a_slot() {
        let store = SessionStore::new();
        let ids: Vec<_> = (0..MAX_SESSIONS)
            .map(|_| store.create(None).unwrap())
            .collect();
        let error = store.create(None).unwrap_err();
        assert!(error.contains("close_session"), "{error}");
        store.close(&ids[0]).unwrap();
        store.create(None).unwrap();
    }

    #[test]
    fn an_out_of_range_frequency_is_refused() {
        let store = SessionStore::new();
        assert!(store.create(Some(0.5)).is_err());
        assert!(store.create(Some(9000.0)).is_err());
        assert!(store.create(Some(915.0)).is_ok());
    }
}
