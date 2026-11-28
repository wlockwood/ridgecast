//! Reading and writing RidgeCast network files.
//!
//! The on-disk network format is not a user-interface concern: an automation
//! client needs exactly the same parse, migration, and verification behavior as
//! the desktop application, so this lives outside `app`.
//!
//! Both encodings round-trip the same [`MeshState`]. JSON is chosen by file
//! extension; everything else is treated as YAML. Older files whose node IDs are
//! strings are migrated on load, which is the `bool` in the load results below.

use crate::graph::routing::{MeshNetwork, MeshState};
use std::path::Path;

pub const ONLINE_ADMIN_EXTENSION: &str = "ridgecast-online";

pub fn is_online_admin_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case(ONLINE_ADMIN_EXTENSION))
}

/// Whether a path names a JSON network. Everything else is read as YAML.
pub fn path_is_json(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
}

/// Reads a network from disk, reporting whether legacy node IDs were migrated.
pub fn read_network_file(path: &Path) -> Result<(MeshNetwork, bool), String> {
    read_network_file_cancellable(path, &std::sync::atomic::AtomicBool::new(false))
}

/// The largest network file that will be read.
///
/// Far beyond any real network, embedded overlays included. It exists so that a
/// wrong path — a disk image, a log, a device that never reaches end of file —
/// fails with a message instead of exhausting memory.
pub const MAX_NETWORK_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// As `read_network_file`, checking `cancel` before reading, while resolving vector overlay
/// references, and before returning. Blocking file I/O: worker threads only.
pub fn read_network_file_cancellable(
    path: &Path,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(MeshNetwork, bool), String> {
    read_network_file_guarded(path, cancel, &crate::path_safety::refuse_remote_reference)
}

/// Reads a network, loading referenced overlays only from paths `allow_reference`
/// accepts. See [`crate::vector_layers::VectorOverlay::resolve_reference_with`].
pub fn read_network_file_guarded(
    path: &Path,
    cancel: &std::sync::atomic::AtomicBool,
    allow_reference: &dyn Fn(&Path) -> Result<(), String>,
) -> Result<(MeshNetwork, bool), String> {
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err("Network load canceled.".into());
    }
    if is_online_admin_path(path) {
        return Err("Open the online network admin file in the RidgeCast desktop app.".into());
    }
    let content = read_text_capped(path, MAX_NETWORK_FILE_BYTES)
        .map_err(|error| format!("Could not read {}: {error}", path.display()))?;
    let is_json = path_is_json(path);
    let (mut mesh, migrated) = deserialize_network_state(&content, is_json).map_err(|error| {
        format!(
            "Could not parse network {}: {error}",
            if is_json { "JSON" } else { "YAML" }
        )
    })?;
    for layer in &mut mesh.config.vector_overlays {
        layer.resolve_reference_with(path, cancel, allow_reference)?;
    }
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err("Network load canceled.".into());
    }
    Ok((mesh, migrated))
}

/// Reads UTF-8 text, refusing anything longer than `limit` bytes.
///
/// The length is enforced on the bytes actually read, not on reported metadata,
/// because a device or pipe reports a length of zero and then never ends.
fn read_text_capped(path: &Path, limit: u64) -> std::io::Result<String> {
    use std::io::Read;
    let mut content = String::new();
    std::fs::File::open(path)?
        .take(limit + 1)
        .read_to_string(&mut content)?;
    if content.len() as u64 > limit {
        return Err(std::io::Error::other(format!(
            "the file is larger than the {} MiB a network file may be",
            limit / (1024 * 1024)
        )));
    }
    Ok(content)
}

#[cfg(test)]
mod guarded_read_tests {
    use super::*;

    #[test]
    fn ordinary_network_commands_do_not_read_or_replace_admin_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("network.RIDGECAST-ONLINE");
        std::fs::write(&path, "private file").unwrap();
        assert!(
            read_network_file(&path)
                .err()
                .unwrap()
                .contains("admin file")
        );
        let state = MeshNetwork::new().to_state();
        assert!(
            write_network_file(&path, &state)
                .unwrap_err()
                .contains("admin files")
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), "private file");
    }

    #[test]
    fn text_limit_counts_actual_utf8_bytes_and_accepts_the_boundary() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("network.json");
        std::fs::write(&path, "éééé").unwrap();
        assert_eq!(read_text_capped(&path, 8).unwrap(), "éééé");
        assert!(read_text_capped(&path, 7).is_err());
        std::fs::write(&path, "123456789").unwrap();
        assert!(read_text_capped(&path, 8).is_err());
    }

    #[test]
    fn refused_overlay_reference_stays_authored_without_loading_features() {
        use crate::vector_layers::{VectorOverlay, VectorStorageMode};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("network.json");
        let source = directory.path().join("roads.geojson");
        std::fs::write(&source, r#"{"type":"Point","coordinates":[-105,40]}"#).unwrap();
        let mut mesh = MeshNetwork::new();
        mesh.config.vector_overlays.push(VectorOverlay {
            storage_mode: VectorStorageMode::ReferencedPath(source.clone()),
            ..Default::default()
        });
        write_network_file(&path, &mesh.to_state()).unwrap();
        let checked = std::cell::Cell::new(false);
        let (loaded, _) = read_network_file_guarded(
            &path,
            &std::sync::atomic::AtomicBool::new(false),
            &|reference| {
                assert_eq!(reference, source);
                checked.set(true);
                Err("reference refused by operator policy".to_string())
            },
        )
        .unwrap();
        assert!(checked.get());
        let overlay = &loaded.config.vector_overlays[0];
        assert!(overlay.features.is_empty());
        assert_eq!(
            overlay.load_error.as_deref(),
            Some("reference refused by operator policy")
        );
        assert!(matches!(
            overlay.storage_mode,
            VectorStorageMode::ReferencedPath(_)
        ));
    }
}

/// Returns a copy of `state` for saving to `path`, with vector overlay source paths under the
/// file's directory rewritten relative to it so the project folder stays portable. Paths
/// elsewhere stay absolute. Canonicalizes the directory (disk access): run it on a worker.
pub fn state_for_project_path(state: &MeshState, path: &Path) -> MeshState {
    let mut state = state.clone();
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let directory = directory
        .canonicalize()
        .unwrap_or_else(|_| directory.to_path_buf());
    for layer in &mut state.config.vector_overlays {
        if let crate::vector_layers::VectorStorageMode::ReferencedPath(source) =
            &mut layer.storage_mode
            && let Ok(relative) = source.strip_prefix(&directory)
        {
            *source = relative.to_path_buf();
        }
        if let Some(source) = &mut layer.source_path
            && let Ok(relative) = source.strip_prefix(&directory)
        {
            *source = relative.to_path_buf();
        }
    }
    state
}

/// Writes a network to disk in the encoding `path`'s extension implies.
///
/// The content is verified by re-parsing it before anything reaches the
/// filesystem, so a network that cannot be read back never replaces a file that
/// can.
pub fn write_network_file(path: &Path, state: &MeshState) -> Result<(), String> {
    if is_online_admin_path(path) {
        return Err("Choose JSON or YAML for a local network. That extension is reserved for online network admin files.".into());
    }
    let content =
        serialize_network_state(&state_for_project_path(state, path), path_is_json(path))?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create {}: {error}", parent.display()))?;
    }
    crate::config::write_settings_atomically(path, content.as_bytes())
        .map_err(|error| format!("Could not write {}: {error}", path.display()))
}

/// Parses a network, reporting whether legacy string node IDs were migrated.
pub fn deserialize_network_state(
    content: &str,
    is_json: bool,
) -> Result<(MeshNetwork, bool), String> {
    let state_result: Result<crate::graph::routing::MeshState, String> = if is_json {
        serde_json::from_str(content).map_err(|error| error.to_string())
    } else {
        serde_yaml::from_str(content).map_err(|error| error.to_string())
    };
    let parse_error = match state_result {
        Ok(state) => return Ok((MeshNetwork::from_state(state), false)),
        Err(error) => error,
    };

    let mut document: serde_json::Value = if is_json {
        serde_json::from_str(content).map_err(|error| error.to_string())?
    } else {
        serde_yaml::from_str(content).map_err(|error| error.to_string())?
    };
    if !migrate_legacy_node_ids(&mut document)? {
        return Err(parse_error);
    }

    let state = serde_json::from_value(document).map_err(|error| error.to_string())?;
    Ok((MeshNetwork::from_state(state), true))
}

/// Rewrites an older document in place: string, null, or missing node IDs become fresh `u32`s
/// (existing numeric IDs are kept and never reused), link and azimuth-target references are
/// remapped, coordinates nested under `location`/`decoded_payload` are lifted to `lat`/`lon`,
/// and `next_node_id` is recomputed. Returns `Ok(false)` when nothing needed migrating, so
/// the caller can report the original parse error.
fn migrate_legacy_node_ids(document: &mut serde_json::Value) -> Result<bool, String> {
    let root = document
        .as_object_mut()
        .ok_or_else(|| "network root must be an object".to_string())?;
    let nodes = root
        .get_mut("nodes")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or_else(|| "network must contain a nodes array".to_string())?;
    let has_legacy_ids = nodes.iter().any(|node| match node.get("id") {
        Some(v) => v.is_string() || v.is_null(),
        None => true,
    });
    let has_nested_coords = nodes.iter().any(|node| {
        (node.get("lat").is_none() || node.get("lat").is_some_and(serde_json::Value::is_null))
            && (node.get("location").is_some() || node.get("decoded_payload").is_some())
    });
    if !has_legacy_ids && !has_nested_coords {
        return Ok(false);
    }

    if has_nested_coords {
        for node in nodes.iter_mut() {
            if let Some(obj) = node.as_object_mut()
                && (obj.get("lat").is_none()
                    || obj.get("lat").is_some_and(serde_json::Value::is_null))
            {
                let mut extracted_lat = None;
                let mut extracted_lon = None;
                if let Some(loc) = obj.get("location").and_then(serde_json::Value::as_object) {
                    extracted_lat = loc.get("latitude").or_else(|| loc.get("lat")).cloned();
                    extracted_lon = loc.get("longitude").or_else(|| loc.get("lon")).cloned();
                } else if let Some(payload) = obj
                    .get("decoded_payload")
                    .and_then(serde_json::Value::as_object)
                {
                    extracted_lat = payload
                        .get("lat")
                        .or_else(|| payload.get("latitude"))
                        .cloned();
                    extracted_lon = payload
                        .get("lon")
                        .or_else(|| payload.get("longitude"))
                        .cloned();
                }
                if let Some(lat) = extracted_lat {
                    obj.insert("lat".to_string(), lat);
                }
                if let Some(lon) = extracted_lon {
                    obj.insert("lon".to_string(), lon);
                }
            }
        }
    }

    let mut used_ids = std::collections::HashSet::new();
    let mut legacy_ids = Vec::new();
    for (index, node) in nodes.iter().enumerate() {
        match node.get("id") {
            Some(id) if id.is_string() => {
                legacy_ids.push(id.as_str().unwrap().to_owned());
            }
            Some(id) if id.is_null() => {
                let name = node
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                legacy_ids.push(format!("__generated_id_{index}_{name}"));
            }
            None => {
                let name = node
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                legacy_ids.push(format!("__generated_id_{index}_{name}"));
            }
            Some(id) => {
                if let Some(id_num) = id.as_u64() {
                    let id_u32 = u32::try_from(id_num)
                        .map_err(|_| format!("node ID {id_num} is outside the u32 range"))?;
                    if !used_ids.insert(id_u32) {
                        return Err(format!("network contains duplicate node ID {id_u32}"));
                    }
                } else {
                    return Err("node ID must be a string, u32, or omitted".to_string());
                }
            }
        }
    }

    let mut id_map = std::collections::HashMap::new();
    let mut next_id = 1_u32;
    for legacy_id in legacy_ids {
        if id_map.contains_key(&legacy_id) {
            return Err(format!("network contains duplicate node ID {legacy_id:?}"));
        }
        while used_ids.contains(&next_id) {
            next_id = next_id
                .checked_add(1)
                .ok_or_else(|| "network has exhausted the u32 node ID range".to_string())?;
        }
        id_map.insert(legacy_id, next_id);
        used_ids.insert(next_id);
    }

    for (index, node) in nodes.iter_mut().enumerate() {
        let node = node
            .as_object_mut()
            .ok_or_else(|| "node must be an object".to_string())?;
        let name = node
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let legacy_key = match node.get("id") {
            Some(id) if id.is_string() => Some(id.as_str().unwrap().to_string()),
            Some(id) if id.is_null() => Some(format!("__generated_id_{index}_{name}")),
            None => Some(format!("__generated_id_{index}_{name}")),
            _ => None,
        };
        if let Some(key) = legacy_key {
            node.insert("id".to_string(), serde_json::Value::from(id_map[&key]));
        }
        migrate_node_reference(node, "antenna_azimuth_target_id", &id_map)?;
    }

    if let Some(links) = root
        .get_mut("links")
        .and_then(serde_json::Value::as_array_mut)
    {
        for link in links {
            let link = link
                .as_object_mut()
                .ok_or_else(|| "link must be an object".to_string())?;
            migrate_node_reference(link, "source_id", &id_map)?;
            migrate_node_reference(link, "target_id", &id_map)?;
        }
    }
    if let Some(systems) = root
        .get_mut("systems")
        .and_then(serde_json::Value::as_object_mut)
    {
        for system in systems.values_mut() {
            let system = system
                .as_object_mut()
                .ok_or_else(|| "system must be an object".to_string())?;
            migrate_node_reference(system, "antenna_azimuth_target_id", &id_map)?;
        }
    }

    if !root.contains_key("systems") {
        root.insert("systems".to_string(), serde_json::json!({}));
    }
    if !root.contains_key("links") {
        root.insert("links".to_string(), serde_json::json!([]));
    }

    // Erroring rather than falling back matters: the obvious fallback, u32::MAX,
    // is itself a live ID whenever it is the maximum, so the next node added
    // would silently collide with an existing one. The legacy-ID loop above
    // already refuses the same exhaustion; this agrees with it.
    let next_node_id = match used_ids.iter().copied().max() {
        Some(max) => max
            .checked_add(1)
            .ok_or_else(|| "network has exhausted the u32 node ID range".to_string())?,
        None => 1,
    };
    root.insert(
        "next_node_id".to_string(),
        serde_json::Value::from(next_node_id),
    );
    Ok(true)
}

fn migrate_node_reference(
    object: &mut serde_json::Map<String, serde_json::Value>,
    field: &str,
    id_map: &std::collections::HashMap<String, u32>,
) -> Result<(), String> {
    let Some(value) = object.get_mut(field) else {
        return Ok(());
    };
    if value.is_null() || value.as_u64().is_some() {
        return Ok(());
    }
    let legacy_id = value
        .as_str()
        .ok_or_else(|| format!("{field} must be a string or u32"))?;
    let id = id_map
        .get(legacy_id)
        .ok_or_else(|| format!("{field} references unknown node ID {legacy_id:?}"))?;
    *value = serde_json::Value::from(*id);
    Ok(())
}

/// Encodes a network, verifying that the result parses back before returning it.
pub fn serialize_network_state(
    state: &crate::graph::routing::MeshState,
    is_json: bool,
) -> Result<String, String> {
    serialize_network_state_limited(state, is_json, MAX_NETWORK_FILE_BYTES)
}

fn serialize_network_state_limited(
    state: &MeshState,
    is_json: bool,
    limit: u64,
) -> Result<String, String> {
    // JSON converts nonfinite floats to null, which silently clears optional
    // overrides; YAML can preserve them as .nan/.inf. Check every serialized
    // numeric field before either encoder can replace a readable document.
    validate_finite_numbers(state)
        .map_err(|error| format!("Could not serialize network: {error}"))?;
    let mut bounded: Option<MeshState> = None;
    let content = loop {
        let current = bounded.as_ref().unwrap_or(state);
        let mut output = BoundedOutput::new(limit);
        let result = if is_json {
            serde_json::to_writer_pretty(&mut output, current).map_err(|error| error.to_string())
        } else {
            serde_yaml::to_writer(&mut output, current).map_err(|error| error.to_string())
        };
        if result.is_ok() {
            break String::from_utf8(output.bytes).map_err(|error| error.to_string())?;
        }
        if !output.exceeded {
            return Err(format!(
                "Could not serialize network: {}",
                result.unwrap_err()
            ));
        }
        let Some(cache) = current.network_link_cache.as_ref() else {
            return Err("The network exceeds the network-file size limit even without optional link evidence; the existing file was preserved.".into());
        };
        let keep = cache.records().count() / 2;
        let smaller = (keep > 0).then(|| cache.truncated(keep));
        bounded
            .get_or_insert_with(|| state.clone())
            .network_link_cache = smaller;
    };
    let verification: Result<crate::graph::routing::MeshState, String> = if is_json {
        serde_json::from_str(&content).map_err(|error| error.to_string())
    } else {
        serde_yaml::from_str(&content).map_err(|error| error.to_string())
    };
    verification.map_err(|error| format!("Could not verify saved network: {error}"))?;
    Ok(content)
}

/// Bounded serialization buffer shared by project and recovery writers. No
/// failed size attempt allocates an output larger than the accepted reader cap.
pub(crate) struct BoundedOutput {
    pub bytes: Vec<u8>,
    pub exceeded: bool,
    limit: u64,
}
impl BoundedOutput {
    pub fn new(limit: u64) -> Self {
        Self {
            bytes: Vec::new(),
            exceeded: false,
            limit,
        }
    }
}
impl std::io::Write for BoundedOutput {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if self
            .bytes
            .len()
            .checked_add(buffer.len())
            .is_none_or(|len| len as u64 > self.limit)
        {
            self.exceeded = true;
            return Err(std::io::Error::other(
                "serialized payload exceeds its size limit",
            ));
        }
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A serialization traversal that validates numbers without copying the graph
/// into another serialized value tree. It follows the same custom serializers
/// and omitted fields as the JSON and YAML encoders.
pub(crate) fn validate_finite_numbers(value: &impl serde::Serialize) -> Result<(), String> {
    serde::Serialize::serialize(value, FiniteNumbers).map_err(|error| error.to_string())
}

#[derive(Clone, Copy)]
struct FiniteNumbers;
type NumberResult = Result<(), serde::de::value::Error>;

macro_rules! accept_scalar {
    ($($method:ident($value:ident: $kind:ty)),* $(,)?) => {
        $(fn $method(self, $value: $kind) -> NumberResult { Ok(()) })*
    };
}

impl serde::Serializer for FiniteNumbers {
    type Ok = ();
    type Error = serde::de::value::Error;
    type SerializeSeq = Self;
    type SerializeTuple = Self;
    type SerializeTupleStruct = Self;
    type SerializeTupleVariant = Self;
    type SerializeMap = Self;
    type SerializeStruct = Self;
    type SerializeStructVariant = Self;

    accept_scalar! {
        serialize_bool(_value: bool),
        serialize_i8(_value: i8),
        serialize_i16(_value: i16),
        serialize_i32(_value: i32),
        serialize_i64(_value: i64),
        serialize_i128(_value: i128),
        serialize_u8(_value: u8),
        serialize_u16(_value: u16),
        serialize_u32(_value: u32),
        serialize_u64(_value: u64),
        serialize_u128(_value: u128),
        serialize_char(_value: char),
        serialize_str(_value: &str),
        serialize_bytes(_value: &[u8]),
    }

    fn serialize_f32(self, value: f32) -> NumberResult {
        self.serialize_f64(f64::from(value))
    }
    fn serialize_f64(self, value: f64) -> NumberResult {
        if value.is_finite() {
            Ok(())
        } else {
            Err(serde::ser::Error::custom(
                "Network contains a non-finite number (NaN or infinity).",
            ))
        }
    }
    fn serialize_none(self) -> NumberResult {
        Ok(())
    }
    fn serialize_some<T: serde::Serialize + ?Sized>(self, value: &T) -> NumberResult {
        value.serialize(self)
    }
    fn serialize_unit(self) -> NumberResult {
        Ok(())
    }
    fn serialize_unit_struct(self, _name: &'static str) -> NumberResult {
        Ok(())
    }
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
    ) -> NumberResult {
        Ok(())
    }
    fn serialize_newtype_struct<T: serde::Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> NumberResult {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: serde::Serialize + ?Sized>(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        value: &T,
    ) -> NumberResult {
        value.serialize(self)
    }
    fn serialize_seq(self, _len: Option<usize>) -> Result<Self, Self::Error> {
        Ok(self)
    }
    fn serialize_tuple(self, _len: usize) -> Result<Self, Self::Error> {
        Ok(self)
    }
    fn serialize_tuple_struct(self, _name: &'static str, _len: usize) -> Result<Self, Self::Error> {
        Ok(self)
    }
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self, Self::Error> {
        Ok(self)
    }
    fn serialize_map(self, _len: Option<usize>) -> Result<Self, Self::Error> {
        Ok(self)
    }
    fn serialize_struct(self, _name: &'static str, _len: usize) -> Result<Self, Self::Error> {
        Ok(self)
    }
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self, Self::Error> {
        Ok(self)
    }
    fn collect_str<T: std::fmt::Display + ?Sized>(self, _value: &T) -> NumberResult {
        Ok(())
    }
}

macro_rules! check_fields {
    ($trait:ident, $method:ident $(, $key:ident: $kind:ty)?) => {
        impl serde::ser::$trait for FiniteNumbers {
            type Ok = ();
            type Error = serde::de::value::Error;
            fn $method<T: serde::Serialize + ?Sized>(
                &mut self,
                $($key: $kind,)?
                value: &T,
            ) -> NumberResult {
                value.serialize(*self)
            }
            fn end(self) -> NumberResult {
                Ok(())
            }
        }
    };
}
check_fields!(SerializeSeq, serialize_element);
check_fields!(SerializeTuple, serialize_element);
check_fields!(SerializeTupleStruct, serialize_field);
check_fields!(SerializeTupleVariant, serialize_field);
check_fields!(SerializeStruct, serialize_field, _key: &'static str);
check_fields!(SerializeStructVariant, serialize_field, _key: &'static str);

impl serde::ser::SerializeMap for FiniteNumbers {
    type Ok = ();
    type Error = serde::de::value::Error;
    fn serialize_key<T: serde::Serialize + ?Sized>(&mut self, key: &T) -> NumberResult {
        key.serialize(*self)
    }
    fn serialize_value<T: serde::Serialize + ?Sized>(&mut self, value: &T) -> NumberResult {
        value.serialize(*self)
    }
    fn end(self) -> NumberResult {
        Ok(())
    }
}

#[cfg(test)]
mod network_persistence_tests {
    use super::*;
    use crate::graph::models::{DirectedLink, NodeProfile};

    #[test]
    fn oversized_optional_cache_is_trimmed_without_blocking_authored_network_saves() {
        use crate::graph::{
            link_results::{NetworkLinkCache, PairOutcome, PairRecord, PruneReason},
            models::NodeProfile,
        };
        let mut mesh = MeshNetwork::new();
        for id in 1..=2 {
            mesh.add_node(NodeProfile {
                id,
                name: format!("Preserve authored site {id}"),
                ..Default::default()
            });
        }
        let limit = serialize_network_state(&mesh.to_state(), true)
            .unwrap()
            .len() as u64
            + 4000;
        let mut cache = NetworkLinkCache::new("e".repeat(64), 10.0);
        cache.append(
            (0..128)
                .map(|_| PairRecord {
                    source: 1,
                    target: 2,
                    outcome: PairOutcome::Pruned {
                        reason: PruneReason::RadioHorizon,
                    },
                })
                .collect(),
        );
        mesh.network_link_cache = Some(cache);
        let text = serialize_network_state_limited(&mesh.to_state(), true, limit).unwrap();
        assert!(text.len() as u64 <= limit);
        let (loaded, _) = deserialize_network_state(&text, true).unwrap();
        assert_eq!(loaded.get_node(1).unwrap().name, "Preserve authored site 1");
        let kept = loaded.network_link_cache.unwrap().len();
        assert!(kept > 0 && kept < 128);
        assert_eq!(
            mesh.network_link_cache.unwrap().len(),
            128,
            "saving must not trim the live ledger"
        );
    }

    #[test]
    fn network_files_preserve_sparse_link_states_and_ignore_unknown_optional_cache_versions() {
        use crate::graph::{
            link_results::{NetworkLinkCache, PairOutcome, PairRecord, PruneReason},
            models::{DirectedLink, NodeProfile},
        };
        let mut mesh = MeshNetwork::new();
        for id in 1..=3 {
            mesh.add_node(NodeProfile {
                id,
                ..Default::default()
            });
        }
        let mut cache = NetworkLinkCache::new("a".repeat(64), 10.0);
        cache.append(vec![
            PairRecord {
                source: 1,
                target: 2,
                outcome: PairOutcome::evaluated(
                    DirectedLink {
                        source_id: 1,
                        target_id: 2,
                        snr_db: 9.0,
                        path_loss_db: 123.5,
                        rsl_dbm: -100.0,
                        receiver_noise: None,
                        provenance: Default::default(),
                    },
                    10.0,
                ),
            },
            PairRecord {
                source: 2,
                target: 1,
                outcome: PairOutcome::Pruned {
                    reason: PruneReason::RadioHorizon,
                },
            },
        ]);
        mesh.network_link_cache = Some(cache);
        for json in [true, false] {
            let encoded = serialize_network_state(&mesh.to_state(), json).unwrap();
            let (loaded, _) = deserialize_network_state(&encoded, json).unwrap();
            let cache = loaded.network_link_cache.unwrap();
            assert!(
                matches!(cache.get(1,2),Some(PairOutcome::BelowMargin {link}) if link.path_loss_db==123.5)
            );
            assert!(matches!(cache.get(2, 1), Some(PairOutcome::Pruned { .. })));
            assert!(cache.get(1, 3).is_none());
            assert_eq!(cache.len(), 2);
        }
        let mut state = serde_json::to_value(mesh.to_state()).unwrap();
        state["network_link_cache"] = serde_json::json!({"version":999,"new_future_format":true});
        let (loaded, _) = deserialize_network_state(&state.to_string(), true).unwrap();
        assert_eq!(loaded.nodes().count(), 3);
        assert!(loaded.network_link_cache.is_none());
        state.as_object_mut().unwrap().remove("network_link_cache");
        assert!(
            deserialize_network_state(&state.to_string(), true)
                .unwrap()
                .0
                .network_link_cache
                .is_none()
        );
    }

    #[test]
    fn nonfinite_values_cannot_replace_json_or_yaml_project_files() {
        let directory = tempfile::tempdir().unwrap();
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            ..Default::default()
        });
        let valid = mesh.to_state();
        for extension in ["json", "yaml"] {
            let path = directory.path().join(format!("network.{extension}"));
            write_network_file(&path, &valid).unwrap();
            let before = std::fs::read(&path).unwrap();
            for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                for optional in [false, true] {
                    let mut invalid = valid.clone();
                    if optional {
                        invalid.nodes[0].tx_power_dbm = Some(value);
                    } else {
                        invalid.nodes[0].lat = value;
                    }
                    assert!(
                        write_network_file(&path, &invalid).is_err(),
                        "{extension}, optional={optional}, value={value}"
                    );
                    assert_eq!(before, std::fs::read(&path).unwrap());
                }
            }
        }
    }

    #[test]
    fn nonfinite_nested_system_and_vector_numbers_are_rejected() {
        let valid = MeshNetwork::new().to_state();
        let mut invalid_system = valid.clone();
        invalid_system
            .systems
            .get_mut("Default System")
            .unwrap()
            .receiver_noise_figure_db = Some(f64::INFINITY);
        let mut invalid_style = valid.clone();
        invalid_style
            .config
            .vector_overlays
            .push(crate::vector_layers::VectorOverlay {
                stroke_width: f32::NAN,
                ..Default::default()
            });
        let mut invalid_geometry = valid.clone();
        invalid_geometry
            .config
            .vector_overlays
            .push(crate::vector_layers::VectorOverlay {
                features: std::sync::Arc::new(vec![crate::vector_layers::VectorFeature {
                    name: None,
                    geometry: crate::vector_layers::VectorGeometry::Point {
                        lat: 0.0,
                        lon: f64::NEG_INFINITY,
                    },
                }]),
                ..Default::default()
            });
        for state in [invalid_system, invalid_style, invalid_geometry] {
            for is_json in [false, true] {
                assert!(serialize_network_state(&state, is_json).is_err());
            }
        }
    }

    #[test]
    fn an_exhausted_id_range_is_refused_rather_than_reusing_a_live_id() {
        // u32::MAX is a perfectly parseable ID, so a hand-edited or corrupt file
        // can reach this without anything like four billion nodes. The old
        // fallback handed back u32::MAX itself, which the next added node would
        // have collided with silently.
        let mut document = serde_json::json!({
            "nodes": [
                { "id": u32::MAX, "name": "edge" },
                { "id": "legacy-a", "name": "legacy" }
            ],
            "systems": {}
        });
        let error = migrate_legacy_node_ids(&mut document).unwrap_err();
        assert!(error.contains("exhausted"), "{error}");
    }

    #[test]
    fn migrates_legacy_string_ids_and_preserves_references() {
        let mut mesh = MeshNetwork::new();
        mesh.systems_mut()
            .get_mut("Default System")
            .unwrap()
            .antenna_azimuth_target_id = Some(1);
        mesh.add_node(NodeProfile {
            id: 1,
            name: "Alpha".to_string(),
            lat: 47.6,
            lon: -122.3,
            antenna_azimuth_target_id: Some(2),
            ..NodeProfile::default()
        });
        mesh.add_node(NodeProfile {
            id: 2,
            name: "Bravo".to_string(),
            lat: 47.7,
            lon: -122.4,
            ..NodeProfile::default()
        });
        mesh.add_link(DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 100.0,
            snr_db: 10.0,
            rsl_dbm: -90.0,
            receiver_noise: None,
            provenance: Default::default(),
        });

        let mut legacy = serde_json::to_value(mesh.to_state()).unwrap();
        for node in legacy["nodes"].as_array_mut().unwrap() {
            let legacy_id = if node["id"] == 1 { "alpha" } else { "bravo" };
            node["id"] = serde_json::Value::from(legacy_id);
            if node["antenna_azimuth_target_id"] == 2 {
                node["antenna_azimuth_target_id"] = serde_json::Value::from("bravo");
            }
        }
        legacy["links"][0]["source_id"] = serde_json::Value::from("alpha");
        legacy["links"][0]["target_id"] = serde_json::Value::from("bravo");
        legacy["systems"]["Default System"]["antenna_azimuth_target_id"] =
            serde_json::Value::from("alpha");

        for is_json in [true, false] {
            let content = if is_json {
                serde_json::to_string(&legacy).unwrap()
            } else {
                serde_yaml::to_string(&legacy).unwrap()
            };
            let (migrated, was_migrated) = deserialize_network_state(&content, is_json).unwrap();

            assert!(was_migrated);
            assert_eq!(migrated.next_node_id, 3);
            assert_eq!(
                migrated.get_node(1).unwrap().antenna_azimuth_target_id,
                Some(2)
            );
            assert_eq!(
                migrated
                    .systems
                    .get("Default System")
                    .unwrap()
                    .antenna_azimuth_target_id,
                Some(1)
            );
            let link = migrated.links().next().unwrap();
            assert_eq!((link.source_id, link.target_id), (1, 2));
        }
    }

    #[test]
    fn current_json_and_yaml_saves_round_trip() {
        let mut mesh = MeshNetwork::new();
        mesh.config.coverage_range_m = 15000.0;
        mesh.config.coverage_hex_resolution_m = 35.0;
        mesh.add_node(NodeProfile {
            id: 1,
            name: "Saved node".to_string(),
            lat: 47.6,
            lon: -122.3,
            ..NodeProfile::default()
        });
        let state = mesh.to_state();

        for is_json in [true, false] {
            let content = serialize_network_state(&state, is_json).unwrap();
            let (reloaded, was_migrated) = deserialize_network_state(&content, is_json).unwrap();
            assert!(!was_migrated);
            assert_eq!(reloaded.get_node(1).unwrap().name, "Saved node");
            assert_eq!(reloaded.config.coverage_range_m, 15000.0);
            assert_eq!(reloaded.config.coverage_hex_resolution_m, 35.0);
        }
    }

    #[test]
    fn test_load_all_existing_network_files() {
        let files = [
            "network.json",
            "network.yaml",
            "networks/KMD network.json",
            "networks/MeshAmerica Proposal.json",
            "networks/PDX.json",
            "networks/PSRG.json",
        ];
        for f in files {
            let path = Path::new(f);
            if path.exists() {
                let res = read_network_file(path);
                assert!(
                    res.is_ok(),
                    "Failed to read network file {f}: {:?}",
                    res.err()
                );
            }
        }
    }

    #[test]
    fn migrates_missing_node_ids_and_quoted_coords() {
        let json = r#"{
            "nodes": [
                {
                    "name": "Unnumbered Alpha",
                    "lat": "47.676",
                    "lon": "-122.355"
                },
                {
                    "name": "Nested Bravo",
                    "location": {
                        "latitude": 47.669,
                        "longitude": -122.384
                    }
                }
            ],
            "systems": {},
            "links": []
        }"#;

        let (mesh, migrated) = deserialize_network_state(json, true).unwrap();
        assert!(migrated);
        assert_eq!(mesh.nodes().count(), 2);
        let alpha = mesh.nodes().find(|n| n.name == "Unnumbered Alpha").unwrap();
        assert_eq!(alpha.id, 1);
        assert!((alpha.lat - 47.676).abs() < 1e-6);
        assert!((alpha.lon - -122.355).abs() < 1e-6);

        let bravo = mesh.nodes().find(|n| n.name == "Nested Bravo").unwrap();
        assert_eq!(bravo.id, 2);
        assert!((bravo.lat - 47.669).abs() < 1e-6);
        assert!((bravo.lon - -122.384).abs() < 1e-6);
    }

    #[test]
    fn documents_degree_minute_vs_decimal_shift_pattern() {
        // Demonstrates the exact math behind the 10+ mile discrepancy:
        // 1 deg latitude = ~69.05 statute miles.
        // 47 deg 30.0 min = 47.50 deg decimal.
        // If stored or entered as 47.30 (interpreted as decimal degrees),
        // the position is off by 0.20 deg = 13.81 miles.
        let intended_lat: f64 = 47.0 + 30.0 / 60.0; // 47.50 deg
        let misinterpreted_lat: f64 = 47.30;
        let delta_deg = (intended_lat - misinterpreted_lat).abs();
        let shift_miles = delta_deg * 69.05;
        assert!((shift_miles - 13.81).abs() < 0.1);
        assert!(shift_miles > 10.0);
    }
}
