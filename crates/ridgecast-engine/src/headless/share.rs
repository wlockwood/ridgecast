//! Outputs for other programs: CHIRP repeater lists and geojson.io links.

use super::artifacts::CoverageArtifact;
use super::session::Session;
use crate::coverage_bands::CoverageColorScale;
use crate::export_job::ExportControl;
use crate::graph::models::NodeId;
use crate::jobs::{CoverageMergeMode, CoverageNodeSummary};
use std::collections::HashSet;
use std::path::Path;

/// What a CHIRP export wrote.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ChirpOutcome {
    pub path: std::path::PathBuf,
    pub repeaters: usize,
    pub notes: Vec<String>,
}

/// Writes the network's enabled repeaters as a CHIRP CSV. Blocking I/O: call on a worker.
pub fn export_chirp(
    session: &Session,
    path: &Path,
    overwrite: bool,
) -> Result<ChirpOutcome, String> {
    if !overwrite && path.symlink_metadata().is_ok() {
        return Err(format!(
            "{} already exists. Pass overwrite: true to replace it.",
            path.display()
        ));
    }
    let repeaters =
        crate::graph::repeater::chirp::write(path, &session.mesh, &ExportControl::default())?;
    Ok(ChirpOutcome {
        path: std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
        repeaters,
        notes: vec![
            "CHIRP export is experimental: check frequencies, offsets and tones in CHIRP before \
             programming a radio."
                .to_string(),
        ],
    })
}

/// A geojson.io link and what it draws.
#[derive(Clone, Debug, serde::Serialize)]
pub struct GeoJsonLink {
    /// The whole map travels inside the URL; nothing is uploaded by building it.
    pub url: String,
    pub nodes: usize,
    pub links: usize,
    pub coverage_areas: usize,
    /// Set when coverage was coarsened to fit the URL limit.
    pub coverage_overview_radius_m: Option<f64>,
}

/// Builds a geojson.io link from the visible nodes, optionally with links and coverage.
pub fn geojson_link(
    session: &Session,
    only_nodes: Option<&HashSet<NodeId>>,
    include_links: bool,
    coverage: Option<&CoverageArtifact>,
) -> Result<GeoJsonLink, String> {
    let contributors: Vec<CoverageNodeSummary> = coverage
        .map(|artifact| {
            artifact
                .node_ids
                .iter()
                .map(|&id| CoverageNodeSummary {
                    id,
                    name: session
                        .mesh
                        .get_node(id)
                        .map(|node| node.name.clone())
                        .unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default();
    let coverage = coverage.map(|artifact| {
        // Ownership and redundancy fills encode categories, not fade margins.
        let fade_colors = match artifact.merge_mode {
            CoverageMergeMode::MaxFadeMargin => true,
            CoverageMergeMode::Redundancy => false,
            CoverageMergeMode::BestUnit | CoverageMergeMode::UniqueCoverage => {
                artifact.node_ids.len() == 1
            }
        };
        crate::geojson_link::Coverage {
            cells: &artifact.cells,
            contributors: &contributors,
            resolution_m: artifact.resolution_m,
            color_scale: fade_colors.then_some(CoverageColorScale {
                good: artifact.snr_good,
                fair: artifact.snr_fair,
                marginal: artifact.snr_marginal,
                smooth: false,
            }),
        }
    });
    let link = crate::geojson_link::build(
        &session.mesh,
        only_nodes,
        include_links,
        coverage,
        &ExportControl::default(),
        |_| {},
    )?;
    Ok(GeoJsonLink {
        url: link.url,
        nodes: link.nodes,
        links: link.links,
        coverage_areas: link.coverage_areas,
        coverage_overview_radius_m: link.overview_radius_m,
    })
}
