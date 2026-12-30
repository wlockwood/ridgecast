mod catalog;
mod pbf;

pub(in super::super) use catalog::{CatalogRegion, download, fetch_catalog};

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};

use routx::osm::{CAR_PROFILE, FileFormat, Options, add_features_from_io};
use routx::{Edge, Graph, Node};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{CancellationToken, check};

const CACHE_MAGIC: &[u8; 8] = b"RCROAD01";
const MAX_METADATA_BYTES: usize = 2048;
const MAX_GRAPH_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_GRAPH_NODES: u32 = 12_000_000;
const MAX_EDGES_PER_NODE: u32 = 4096;
const MAX_EXTRACT_BYTES: u64 = 512 * 1024 * 1024;
const SIZE_ERROR: &str = "Road extracts are limited to 512 MiB. Choose a smaller region.";
const CACHE_ERROR: &str =
    "The installed road data could not be read. Download or import the region again.";

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(in super::super) struct Installed {
    pub(in super::super) name: String,
    source: Source,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
enum Source {
    Geofabrik,
    LocalFile,
}

fn cache_dir(root: &Path) -> PathBuf {
    root.join("road-routing")
}

fn graph_path(root: &Path) -> PathBuf {
    cache_dir(root).join("regional-car.bin")
}

pub(in super::super) fn installed(root: &Path) -> Result<Option<Installed>, String> {
    match File::open(graph_path(root)) {
        Ok(file) => read_meta(&mut BufReader::new(file)).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(CACHE_ERROR.into()),
    }
}

pub(in super::super) fn import(
    root: &Path,
    path: &Path,
    cancel: &CancellationToken,
    progress: impl Fn(&'static str),
) -> Result<Installed, String> {
    let name = path.file_name().map_or_else(
        || "Local OpenStreetMap extract".into(),
        |name| name.to_string_lossy().chars().take(200).collect(),
    );
    let meta = Installed {
        name,
        source: Source::LocalFile,
    };
    let file = File::open(path).map_err(|error| format!("Could not open road data. {error}"))?;
    prepare(root, file, meta, cancel, &progress)
}

fn prepare(
    root: &Path,
    file: File,
    meta: Installed,
    cancel: &CancellationToken,
    progress: &impl Fn(&'static str),
) -> Result<Installed, String> {
    check(cancel)?;
    let length = file.metadata().map_err(|error| error.to_string())?.len();
    if length > MAX_EXTRACT_BYTES {
        return Err(SIZE_ERROR.into());
    }
    progress("Preparing a car routing graph…");
    let mut graph = Graph::new();
    let input = pbf::CheckedPbf::new(BufReader::new(file), cancel);
    let options = Options {
        profile: &CAR_PROFILE,
        file_format: FileFormat::Pbf,
        bbox: [0.0; 4],
    };
    // Upstream can panic on malformed feature payloads. Keep the old cache in
    // that case as well, and report a file error from the worker.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        add_features_from_io(&mut graph, &options, BufReader::new(input))
    }))
    .map_err(|_| "The OSM road extract contains malformed data.")?
    .map_err(|error| format!("Could not read the OSM road extract. {error}"))?;
    check(cancel)?;
    if graph.len() < 2 || !graph.0.values().any(|(_, edges)| !edges.is_empty()) {
        return Err("No drivable roads were found in this extract.".into());
    }
    if graph.len() > MAX_GRAPH_NODES as usize {
        return Err("The road graph is too large. Choose a smaller region.".into());
    }
    progress("Saving regional road data…");
    publish(root, &meta, &graph, cancel)?;
    Ok(meta)
}

fn publish(
    root: &Path,
    meta: &Installed,
    graph: &Graph,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let save = || -> io::Result<()> {
        let dir = cache_dir(root);
        fs::create_dir_all(&dir)?;
        let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
        {
            let mut file = BufWriter::new(temporary.as_file_mut());
            let metadata = serde_json::to_vec(meta)?;
            if metadata.len() > MAX_METADATA_BYTES {
                return Err(io::Error::other("The region name is too long."));
            }
            file.write_all(CACHE_MAGIC)?;
            file.write_all(&(metadata.len() as u32).to_le_bytes())?;
            file.write_all(&metadata)?;
            file.write_all(&(graph.len() as u32).to_le_bytes())?;
            let mut record_bytes = 16 + metadata.len() as u64;
            for (&id, (node, edges)) in &graph.0 {
                check_io(cancel)?;
                if !graph.0.contains_key(&node.osm_id) {
                    return Err(io::Error::other(
                        "A restricted road node has no matching OpenStreetMap node.",
                    ));
                }
                let edge_count = edges
                    .iter()
                    .filter(|edge| graph.0.contains_key(&edge.to))
                    .count();
                record_bytes += 28 + edge_count as u64 * 12;
                if edge_count > MAX_EDGES_PER_NODE as usize || record_bytes + 32 > MAX_GRAPH_BYTES {
                    return Err(io::Error::other(
                        "The road graph is too large. Choose a smaller region.",
                    ));
                }
                validate_node(node)?;
                file.write_all(&id.to_le_bytes())?;
                file.write_all(&node.osm_id.to_le_bytes())?;
                file.write_all(&node.lat.to_le_bytes())?;
                file.write_all(&node.lon.to_le_bytes())?;
                file.write_all(&(edge_count as u32).to_le_bytes())?;
                for edge in edges.iter().filter(|edge| graph.0.contains_key(&edge.to)) {
                    validate_edge(edge)?;
                    file.write_all(&edge.to.to_le_bytes())?;
                    file.write_all(&edge.cost.to_le_bytes())?;
                }
            }
            file.flush()?;
        }
        let file = temporary.as_file_mut();
        file.rewind()?;
        let fingerprint = digest(BufReader::new(&mut *file), cancel)?;
        file.write_all(&fingerprint)?;
        file.sync_all()?;
        check_io(cancel)?;
        temporary.persist(graph_path(root))?;
        Ok(())
    };
    save().map_err(|error| format!("Could not save regional road data. {error}"))
}

pub(super) fn load(root: &Path, cancel: &CancellationToken) -> Result<(Installed, Graph), String> {
    let mut file = File::open(graph_path(root)).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            "Install road data for the area to get offline directions."
        } else {
            CACHE_ERROR
        }
    })?;
    let length = file.metadata().map_err(|_| CACHE_ERROR)?.len();
    if !(50..=MAX_GRAPH_BYTES).contains(&length) {
        return Err(CACHE_ERROR.into());
    }
    let payload_len = length - 32;
    let mut file = BufReader::new(&mut file);
    let actual = digest(file.by_ref().take(payload_len), cancel).map_err(|_| CACHE_ERROR)?;
    if actual != bytes::<32>(&mut file).map_err(|_| CACHE_ERROR)? {
        return Err(CACHE_ERROR.into());
    }
    file.rewind().map_err(|_| CACHE_ERROR)?;
    let mut payload = file.take(payload_len);
    let meta = read_meta(&mut payload)?;
    let graph = read_graph(&mut payload, cancel).map_err(|_| CACHE_ERROR)?;
    if payload.limit() != 0 {
        return Err(CACHE_ERROR.into());
    }
    Ok((meta, graph))
}

fn read_meta(file: &mut impl Read) -> Result<Installed, String> {
    let magic = bytes::<8>(file).map_err(|_| CACHE_ERROR)?;
    let length = u32::from_le_bytes(bytes(file).map_err(|_| CACHE_ERROR)?) as usize;
    if &magic != CACHE_MAGIC || !(1..=MAX_METADATA_BYTES).contains(&length) {
        return Err(CACHE_ERROR.into());
    }
    let mut json = vec![0; length];
    file.read_exact(&mut json).map_err(|_| CACHE_ERROR)?;
    serde_json::from_slice(&json).map_err(|_| CACHE_ERROR.into())
}

fn read_graph(file: &mut impl Read, cancel: &CancellationToken) -> io::Result<Graph> {
    let count = u32::from_le_bytes(bytes(file)?);
    if !(2..=MAX_GRAPH_NODES).contains(&count) {
        return Err(io::Error::other(CACHE_ERROR));
    }
    let mut graph = Graph::new();
    for _ in 0..count {
        check_io(cancel)?;
        let node = Node {
            id: i64::from_le_bytes(bytes(file)?),
            osm_id: i64::from_le_bytes(bytes(file)?),
            lat: f32::from_le_bytes(bytes(file)?),
            lon: f32::from_le_bytes(bytes(file)?),
        };
        validate_node(&node)?;
        let edge_count = u32::from_le_bytes(bytes(file)?);
        if edge_count > MAX_EDGES_PER_NODE {
            return Err(io::Error::other(CACHE_ERROR));
        }
        let mut edges = Vec::with_capacity(edge_count as usize);
        for _ in 0..edge_count {
            let edge = Edge {
                to: i64::from_le_bytes(bytes(file)?),
                cost: f32::from_le_bytes(bytes(file)?),
            };
            validate_edge(&edge)?;
            edges.push(edge);
        }
        if graph.0.insert(node.id, (node, edges)).is_some() {
            return Err(io::Error::other(CACHE_ERROR));
        }
    }
    for (node, edges) in graph.0.values() {
        check_io(cancel)?;
        if !graph.0.contains_key(&node.osm_id)
            || edges.iter().any(|edge| !graph.0.contains_key(&edge.to))
        {
            return Err(io::Error::other(CACHE_ERROR));
        }
    }
    Ok(graph)
}

fn validate_node(node: &Node) -> io::Result<()> {
    if node.id == 0
        || node.osm_id == 0
        || !(-90.0..=90.0).contains(&node.lat)
        || !(-180.0..=180.0).contains(&node.lon)
    {
        return Err(io::Error::other("Invalid road node."));
    }
    Ok(())
}

fn validate_edge(edge: &Edge) -> io::Result<()> {
    if edge.to == 0 || !edge.cost.is_finite() || edge.cost < 0.0 {
        return Err(io::Error::other("Invalid road connection."));
    }
    Ok(())
}

fn bytes<const N: usize>(file: &mut impl Read) -> io::Result<[u8; N]> {
    let mut result = [0; N];
    file.read_exact(&mut result)?;
    Ok(result)
}

fn digest(mut file: impl Read, cancel: &CancellationToken) -> io::Result<[u8; 32]> {
    let mut digest = Sha256::new();
    let mut buf = [0; 64 * 1024];
    loop {
        check_io(cancel)?;
        let count = file.read(&mut buf)?;
        if count == 0 {
            return Ok(digest.finalize().into());
        }
        digest.update(&buf[..count]);
    }
}

fn check_io(cancel: &CancellationToken) -> io::Result<()> {
    check(cancel).map_err(io::Error::other)
}

#[cfg(test)]
pub(in super::super) use tests::road_extract;
#[cfg(test)]
mod tests;
