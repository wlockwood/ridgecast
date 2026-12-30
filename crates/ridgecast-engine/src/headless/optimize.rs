//! A one-entry preparation cache per server, keyed by all non-search
//! settings and session identity. A session edit forces a fresh RF run.
use super::{Engine, JobContext, SessionId, SessionStore};
use crate::portfolio::{Prepared, Request, Resources, prepare};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub struct Cache(Mutex<Option<(Value, Arc<Prepared>)>>);

impl Cache {
    pub fn run(
        &self,
        engine: &Engine,
        sessions: &SessionStore,
        id: &SessionId,
        request: &Request,
        ctx: &JobContext,
    ) -> Result<Value, String> {
        let mesh = sessions.with(id, |s| s.mesh.analysis_source_snapshot())?;
        let mut inputs = serde_json::to_value(request).map_err(|e| e.to_string())?;
        inputs["constraints"] = Value::Null;
        let res = Resources::from_engine(engine);
        let key = |mesh: &crate::graph::routing::MeshNetwork| {
            json!([
                id.as_str(),
                mesh.topology_revision(),
                mesh.frequency_mhz,
                mesh.systems,
                mesh.config.ambient_noise,
                inputs,
                res.propagation,
                res.clutter,
                res.terrain.configuration_revision(),
                res.terrain.scene_deletion_revision(),
                res.terrain.local_source_store().revision(),
                res.land_cover.data_revision(),
                res.population.data_revision()
            ])
        };
        let start_key = key(&mesh);
        let cached = self
            .0
            .lock()
            .map_err(|_| "Optimization cache unavailable.")?
            .as_ref()
            .filter(|(k, _)| *k == start_key)
            .map(|(_, p)| Arc::clone(p));
        let reused = cached.is_some();
        let p = if let Some(p) = cached {
            p
        } else {
            ctx.set_phase("Preparing cached RF coverage and backbone");
            Arc::new(prepare(&mesh, &res, request, &ctx.token())?)
        };
        ctx.check()?;
        ctx.set_phase("Comparing portfolios");
        let report = p.solve(&request.constraints, &ctx.token())?;
        ctx.check()?;
        let current = sessions.with(id, |s| s.mesh.analysis_source_snapshot())?;
        // Never relabel a matrix computed from an older terrain revision
        // with a newer key simply because a tile arrived during the solve.
        if key(&current) != start_key
            || engine.propagation() != res.propagation
            || engine.land_cover_config() != res.clutter
        {
            return Err("Session or map sources changed during optimization. Run again.".into());
        }
        let mut value = p.export(&report)?;
        value["reused_matrix"] = json!(reused);
        *self
            .0
            .lock()
            .map_err(|_| "Optimization cache unavailable.")? = Some((start_key, p));
        Ok(value)
    }
}
