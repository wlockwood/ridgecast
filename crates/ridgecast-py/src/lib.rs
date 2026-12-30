//! Offline Python bindings. Engine work always runs with the GIL released.
//! One active operation per network keeps memory bounded, makes cancellation
//! unambiguous and prevents a racing save from observing a partial solve.
use pyo3::{exceptions::PyValueError, prelude::*};
use ridgecast_engine::{
    analysis::viewshed,
    engine::terrain::{ElevationSource, GeoPoint},
    headless::{self as h, JobContext},
    starter::Scenario,
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

#[pyfunction]
fn starter(py: Python<'_>, name: &str, directory: PathBuf) -> PyResult<PathBuf> {
    let scenario = Scenario::ALL
        .into_iter()
        .find(|s| s.slug() == name)
        .ok_or_else(|| PyValueError::new_err("Choose mountain, urban or coastal."))?;
    py.detach(move || {
        scenario
            .materialize(&directory, || Ok(()))
            .map_err(PyValueError::new_err)?;
        Ok(directory.join("network.ridgecast"))
    })
}

#[pyclass(frozen)]
struct Network {
    engine: h::Engine,
    sessions: h::SessionStore,
    id: h::SessionId,
    portfolio: h::optimize::Cache,
    job: Mutex<Option<JobContext>>,
    canceled: AtomicBool,
}

type Object = Py<PyAny>;
type Rows = Vec<(f64, f64, Option<f64>)>;

impl Network {
    fn run<T: Send>(
        &self,
        py: Python<'_>,
        work: impl FnOnce(&JobContext) -> Result<T, String> + Send,
    ) -> PyResult<T> {
        py.detach(|| {
            let ctx = JobContext::standalone("python", "Python analysis");
            {
                let mut slot = self.job.lock().map_err(|_| "Job state unavailable")?;
                if slot.is_some() {
                    return Err("This network already has an active operation".into());
                }
                self.canceled.store(false, Ordering::Release);
                *slot = Some(ctx.clone());
            }
            // Do not hold the state lock during a solve. Another Python thread
            // must be able to signal both the generation and boolean flags.
            let result = work(&ctx);
            self.job.lock().map_err(|_| "Job state unavailable")?.take();
            result
        })
        .map_err(PyValueError::new_err)
    }

    fn report(
        &self,
        py: Python<'_>,
        work: impl FnOnce(&JobContext) -> Result<Value, String> + Send,
    ) -> PyResult<Object> {
        let text = self.run(py, |ctx| work(ctx).map(|v| v.to_string()))?;
        Ok(py.import("json")?.call_method1("loads", (text,))?.unbind())
    }
}

#[pymethods]
impl Network {
    #[new]
    #[pyo3(signature=(path,workspace,cache_dir=None))]
    fn new(
        py: Python<'_>,
        path: PathBuf,
        workspace: PathBuf,
        cache_dir: Option<PathBuf>,
    ) -> PyResult<Self> {
        py.detach(move || {
            let sessions = h::SessionStore::new();
            let id = sessions.open(&path).map_err(PyValueError::new_err)?;
            let engine = h::Engine::new(h::EngineOptions {
                cache_dir: Some(cache_dir.unwrap_or_else(|| workspace.clone())),
                workspace: Some(workspace),
                access: h::NetworkAccess::Offline,
                use_gpu: false,
            })
            .map_err(PyValueError::new_err)?;
            Ok(Self {
                engine,
                sessions,
                id,
                portfolio: Default::default(),
                job: Default::default(),
                canceled: false.into(),
            })
        })
    }

    fn cancel(&self) -> bool {
        let Ok(slot) = self.job.lock() else {
            return false;
        };
        if let Some(ctx) = slot.as_ref() {
            self.canceled.store(true, Ordering::Release);
            ctx.cancel_flag().store(0, Ordering::Relaxed);
            ctx.token().cancel();
            true
        } else {
            false
        }
    }

    fn summary(&self, py: Python<'_>) -> PyResult<Object> {
        self.report(py, |_| self.sessions.with(&self.id, |s| json!(s.summary())))
    }

    #[pyo3(signature=(path,overwrite=false))]
    fn save(&self, py: Python<'_>, path: PathBuf, overwrite: bool) -> PyResult<PathBuf> {
        self.run(py, |_| self.sessions.save(&self.id, &path, overwrite))
    }

    fn elevation(&self, py: Python<'_>, lat: f64, lon: f64) -> PyResult<f64> {
        self.run(py, |_| {
            h::query::validate_coordinate(lat, lon)?;
            let sample = self
                .engine
                .terrain()
                .get_elevation_sample_blocking(lat, lon);
            if matches!(sample.source, ElevationSource::Fallback) {
                return Err("No local elevation at this point.".into());
            }
            Ok(sample.elevation_m)
        })
    }

    fn terrain(&self, py: Python<'_>, lat: f64, lon: f64) -> PyResult<Object> {
        self.report(py, |_| {
            Ok(json!(h::query::point_report(&self.engine, lat, lon, 0.)?))
        })
    }

    fn link(&self, py: Python<'_>, source: u32, target: u32) -> PyResult<Object> {
        self.report(py, |ctx| {
            self.sessions.with(&self.id, |s| {
                if source == target {
                    return Err("Choose distinct radios".into());
                }
                let a = s.mesh.resolve_node(source).ok_or("Unknown transmitter")?;
                let b = s.mesh.resolve_node(target).ok_or("Unknown receiver")?;
                let mhz = a
                    .radio
                    .pair_mhz(b.radio, s.mesh.frequency_mhz)
                    .ok_or("Radios must share a channel at different sites")?;
                Ok(json!(h::link::evaluate_link_cached(
                    &self.engine,
                    &a,
                    &b,
                    mhz,
                    h::link::ReferenceLevel::NoiseFloor,
                    &s.mesh.config.ambient_noise,
                    &|| ctx.is_cancelled()
                )?))
            })?
        })
    }

    /// Each tuple is (latitude, longitude, fade margin in dB or None).
    #[pyo3(signature=(node=None,resolution_m=100.,range_m=2500.))]
    fn coverage(
        &self,
        py: Python<'_>,
        node: Option<u32>,
        resolution_m: f64,
        range_m: f64,
    ) -> PyResult<Rows> {
        self.run(py, |ctx| {
            self.sessions.with(&self.id, |s| {
                let mut request = h::CoverageRequest::new(h::link::default_receiver());
                request.resolution_m = resolution_m;
                request.range_m = range_m;
                if let Some(id) = node {
                    request.transmitters.push(h::CoverageTransmitter::Node(id));
                }
                if request.plan(s)?.estimated_cells > 250_000. {
                    return Err(
                        "Use a coarser grid or smaller range for Python (250000 cells)".into(),
                    );
                }
                let (_, cells) = h::coverage::run_coverage(&self.engine, s, &request, ctx)?;
                Ok(cells
                    .iter()
                    .map(|cell| {
                        let (lat, lon) = cell.center();
                        (
                            lat,
                            lon,
                            (!cell.unavailable_offline && cell.snr_db.is_finite())
                                .then_some(cell.snr_db),
                        )
                    })
                    .collect())
            })?
        })
    }

    #[pyo3(signature=(lat,lon,radius_m=2000.,radius_cells=48,observer_m=10.))]
    fn viewshed(
        &self,
        py: Python<'_>,
        lat: f64,
        lon: f64,
        radius_m: f64,
        radius_cells: usize,
        observer_m: f64,
    ) -> PyResult<Object> {
        self.report(py,|_|self.sessions.with(&self.id,|s|{
            let options=viewshed::Options{radius_m,radius_cells,observer_m,land_cover:true,..viewshed::Options::at(GeoPoint{lat,lon})};
            let result=viewshed::Sources{network:&s.mesh,terrain:self.engine.terrain(),land:self.engine.land_cover(),
                clutter:&self.engine.land_cover_config_forced_on(),propagation:&self.engine.propagation(),catalog:&[]}.compute(options,&self.canceled)?;
            let cells:Vec<_>=result.cells.into_iter().map(|c|c as u8).collect();
            Ok(json!({"side":radius_cells*2+1,"cells":cells,"horizon_deg":result.horizon_deg,"ground_m":result.observer_ground_m}))
        })?)
    }

    #[pyo3(signature=(bounds,resolution_m=250.,range_m=1000.,top=5))]
    fn site_finder(
        &self,
        py: Python<'_>,
        bounds: (f64, f64, f64, f64),
        resolution_m: f64,
        range_m: f64,
        top: usize,
    ) -> PyResult<Object> {
        self.report(py, |ctx| {
            let (min_lon, min_lat, max_lon, max_lat) = bounds;
            let mhz = self.sessions.with(&self.id, |s| s.mesh.frequency_mhz)?;
            let mut search = h::SiteSearch::new(
                h::Bounds {
                    min_lon,
                    min_lat,
                    max_lon,
                    max_lat,
                },
                mhz,
            );
            search.resolution_m = resolution_m;
            search.range_m = range_m;
            search.keep_best = top;
            Ok(json!(h::sites::run_search(&self.engine, &search, ctx)?))
        })
    }

    fn optimize(&self, py: Python<'_>, request: &Bound<'_, PyAny>) -> PyResult<Object> {
        let text: String = py
            .import("json")?
            .call_method1("dumps", (request,))?
            .extract()?;
        self.report(py, |ctx| {
            if text.len() > 1_048_576 {
                return Err("Optimization request exceeds 1 MiB.".into());
            }
            let request = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            self.portfolio
                .run(&self.engine, &self.sessions, &self.id, &request, ctx)
        })
    }

    #[pyo3(signature=(kind="full_n_minus_one"))]
    fn resilience(&self, py: Python<'_>, kind: &str) -> PyResult<Object> {
        self.report(py, |ctx| {
            let request = h::AnalysisRequest::new(
                h::AnalysisKind::from_slug(kind).ok_or("Unknown analysis")?,
            );
            h::links::run_solve(&self.engine, &self.sessions, &self.id, ctx)?;
            self.sessions.with(&self.id, |s| {
                Ok(json!(h::analyze::run_with_engine(
                    s,
                    &request,
                    &ctx.token(),
                    &self.engine
                )?))
            })?
        })
    }
}

#[pymodule]
fn ridgecast_py(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<Network>()?;
    module.add_function(wrap_pyfunction!(starter, module)?)?;
    Ok(())
}
