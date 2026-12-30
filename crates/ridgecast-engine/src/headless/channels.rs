//! Channel previews and atomic session application for CLI and MCP workers.
use super::{SessionId, SessionStore};
use crate::analysis::{
    channels::{Pool, plan},
    jobs::CancellationToken,
};
use serde_json::{Value, json};

pub fn run(
    sessions: &SessionStore,
    id: &SessionId,
    pool: &Pool,
    apply: bool,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    let mut mesh = sessions.with(id, |s| s.mesh.graph_edit_snapshot())?;
    let revision = mesh.topology_revision();
    let result = plan(&mesh, pool, cancel)?;
    let mut report = serde_json::to_value(&result).map_err(|e| e.to_string())?;
    let changes = result.edits.len();
    report["summary"] = json!(format!(
        "{changes} radio edits. Co-channel pairs {} → {}, adjacent {} → {}, shared access {} → {}.",
        result.before.co_channel,
        result.after.co_channel,
        result.before.adjacent,
        result.after.adjacent,
        result.before.tone_clashes,
        result.after.tone_clashes
    ));
    report["applied"] = json!(apply);
    if apply && changes != 0 {
        result.apply(&mut mesh)?;
        let handle = sessions.handle(id)?;
        let mut session = handle.lock().map_err(|_| "Session unavailable.")?;
        if revision != session.mesh.topology_revision()
            || mesh.frequency_mhz != session.mesh.frequency_mhz
            || mesh.systems != session.mesh.systems
        {
            return Err("Network changed. Run the planner again.".into());
        }
        if cancel.is_canceled() {
            return Err("cancelled".into());
        }
        session.mesh.adopt_prepared_graph(mesh);
        session.mesh.links_inputs = None;
        session.mesh.network_link_cache = None;
        session.solve_generation = session.solve_generation.wrapping_add(1);
        session.dirty = true;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_explicit_apply_mutates_a_session() {
        let sessions = SessionStore::new();
        let id = sessions.create(Some(915.)).unwrap();
        sessions
            .with_mut(&id, |s| s.mesh.add_node(Default::default()))
            .unwrap();
        let pool = Pool {
            channels_hz: vec![921_000_000],
            ..Default::default()
        };
        for apply in [false, true] {
            let result = run(&sessions, &id, &pool, apply, &Default::default()).unwrap();
            assert_eq!(result["applied"], apply);
            assert_eq!(
                sessions
                    .with(&id, |s| s.mesh.nodes().next().unwrap().radio.frequency_hz)
                    .unwrap(),
                apply.then_some(921_000_000)
            );
        }
    }
}
