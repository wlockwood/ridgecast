//! Route studies over a retained, currently bound service run.
use super::{CoverageArtifact, Engine, Session};
use crate::analysis::{
    builder::{build_snapshot_cancellable, margin_policy},
    jobs::CancellationToken,
    readiness::{AnalysisNeed, prepare_service},
    routes::{RouteStudy, summarize_route},
};

pub struct RouteRequest<'a> {
    pub layer_id: &'a str,
    /// Zero-based index among the retained routes in the layer.
    pub index: usize,
    pub threshold_db: f64,
}

pub fn analyze_route(
    engine: &Engine,
    session: &Session,
    coverage: &CoverageArtifact,
    request: RouteRequest<'_>,
    cancel: &CancellationToken,
) -> Result<RouteStudy, String> {
    if !(-3276.8..=3276.7).contains(&request.threshold_db) {
        return Err("Route threshold_db must be between -3276.8 and 3276.7 dB.".into());
    }
    let mut layers = session
        .mesh
        .config
        .vector_overlays
        .iter()
        .filter(|v| v.id == request.layer_id);
    let layer = layers.next().ok_or("Choose an imported route layer.")?;
    if request.layer_id.trim().is_empty() || layers.next().is_some() {
        return Err("layer_id must identify one imported route layer.".into());
    }
    cancel.check().map_err(|e| e.to_string())?;
    let provenance = coverage
        .provenance
        .as_ref()
        .ok_or("Recalculate coverage with a known receiver.")?;
    let (snapshot, _) = build_snapshot_cancellable(&session.mesh, &Default::default(), cancel)
        .map_err(|e| e.to_string())?;
    let (source, expected) = coverage
        .service_binding(session, &snapshot, cancel)
        .ok_or("Recalculate two-way coverage for all enabled radios.")?;
    let policy = margin_policy(request.threshold_db);
    let prepared = prepare_service(
        &snapshot,
        AnalysisNeed {
            service: true,
            ..Default::default()
        },
        Some((source, &expected, &coverage.cells)),
        &policy,
        None,
        cancel,
    )
    .map_err(|e| e.to_string())?;
    let evidence = prepared
        .evidence
        .as_ref()
        .ok_or("Recalculate two-way coverage for the current network and receiver.")?;
    let current = || coverage.validate_route_sources(session, engine, evidence, cancel);
    current()?;
    let result = summarize_route(
        layer,
        request.index,
        &prepared,
        provenance.receiver.antenna_height_agl,
        &policy,
        cancel,
    )
    .map_err(|e| e.to_string())?;
    current()?;
    Ok(result)
}
