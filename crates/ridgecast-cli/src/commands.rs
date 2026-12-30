//! One command owns one engine and at most one session on its job worker.
use crate::args::{Args, Operation};
use ridgecast_engine::{
    engine::terrain::RasterBounds,
    export_job::ExportControl,
    headless::{self as h, Engine, JobContext, SessionStore},
    offline_task,
};
use serde_json::{Value, json};

/// Even with overwrite enabled, a command may never replace its own input.
fn separate_output(input: &std::path::Path, output: &std::path::Path) -> Result<(), String> {
    let existing = match output.canonicalize() {
        Ok(existing) => existing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    if existing == input.canonicalize().map_err(|e| e.to_string())? {
        return Err("Output and input must be different files.".into());
    }
    Ok(())
}

pub fn run(args: Args, ctx: JobContext) -> Result<Value, String> {
    ctx.check()?;
    if let Operation::Starter { scenario, ref out } = args.operation {
        scenario.materialize(out, || ctx.check())?;
        return Ok(
            json!({"scenario":scenario.label(),"file":out.join("network.ridgecast"),"cache_dir":out,"workspace":out,"offline":true}),
        );
    }
    let engine = Engine::new(args.engine)?;
    ctx.check()?;
    let sessions = SessionStore::new();
    let control = ExportControl {
        flag: ctx.cancel_flag(),
    };
    let overwrite = args.overwrite;
    let mut value = match args.operation {
        Operation::Starter { .. } => return Err("Starter command already dispatched".into()),
        Operation::Optimize {
            path,
            mut request,
            inventory,
        } => {
            let id = sessions.open_cancellable(&path, &ctx.token())?;
            if let Some(path) = inventory {
                use std::io::Read;
                let mut input = vec![];
                std::fs::File::open(path)
                    .and_then(|f| f.take(1_048_577).read_to_end(&mut input))
                    .map_err(|e| e.to_string())?;
                request
                    .inventory
                    .extend(ridgecast_engine::portfolio::inventory_csv(&input)?);
            }
            h::optimize::Cache::default().run(&engine, &sessions, &id, &request, &ctx)?
        }
        Operation::Channels { path, pool, out } => {
            let id = sessions.open_cancellable(&path, &ctx.token())?;
            let mut report = h::channels::run(&sessions, &id, &pool, out.is_some(), &ctx.token())?;
            if let Some(out) = out {
                ctx.check()?;
                separate_output(&path, &out)?;
                if !matches!(
                    out.extension().and_then(|e| e.to_str()),
                    Some("ridgecast" | "yaml" | "yml" | "json")
                ) {
                    return Err("Use a RidgeCast network extension.".into());
                }
                report["file"] = json!(sessions.save(&id, &out, overwrite)?);
            }
            report
        }
        Operation::Links { path, csv } => {
            let id = sessions.open_cancellable(&path, &ctx.token())?;
            if let Some(output) = &csv {
                separate_output(&path, output)?;
            }
            let solved = h::links::run_solve(&engine, &sessions, &id, &ctx)?;
            sessions.with(&id, |s| -> Result<_, String> {
                let mut result = json!(solved);
                if let Some(path) = csv {
                    h::export::export_links_csv_cancellable(s, &path, overwrite, &control)?;
                    result["file"] = json!(path);
                }
                // A completed solve with no closed paths is still a useful result.
                if solved.links_found > 0 {
                    result["overview"] = json!(h::links::describe_links(s)?);
                }
                Ok(result)
            })??
        }
        Operation::Coverage {
            path,
            node,
            grid,
            archive,
        } => {
            let id = sessions.open_cancellable(&path, &ctx.token())?;
            if let Some(output) = &archive {
                separate_output(&path, output)?;
            }
            let transmitter = node.map(|n| sessions.resolve_node(&id, &n)).transpose()?;
            sessions.with(&id, |s| -> Result<_, String> {
                let request = if let Some(grid) = grid {
                    let mut r = h::CoverageRequest::new(h::link::default_receiver());
                    r.resolution_m = grid.resolution;
                    r.range_m = grid.range;
                    if let Some(id) = transmitter {
                        r.transmitters.push(h::CoverageTransmitter::Node(id));
                    }
                    r
                } else {
                    h::CoverageRequest::from_project(s)?
                };
                let (report, artifact) = h::coverage::run_artifact(&engine, s, &request, &ctx)?;
                let mut result = json!(report);
                if let Some(path) = archive {
                    h::coverage_archive::save(&path, &artifact, overwrite, &control)?;
                    result["file"] = json!(path);
                }
                Ok(result)
            })??
        }
        Operation::Analyze {
            path,
            kind,
            endpoints,
            goal,
        } => {
            let id = sessions.open_cancellable(&path, &ctx.token())?;
            let mut request = h::AnalysisRequest::new(kind);
            if let Some((from, to)) = endpoints {
                request.source = Some(sessions.resolve_node(&id, &from)?);
                request.destination = Some(sessions.resolve_node(&id, &to)?);
                request.overrides.route_goal = goal;
            }
            h::links::run_solve(&engine, &sessions, &id, &ctx)?;
            let report = sessions.with(&id, |s| {
                h::analyze::run_with_engine(s, &request, &ctx.token(), &engine)
            })??;
            json!(report)
        }
        Operation::Export {
            path,
            dir,
            name,
            format,
            archive,
        } => {
            let id = sessions.open_cancellable(&path, &ctx.token())?;
            let mut request = h::ExportRequest::new(dir, name);
            request.formats = h::Formats {
                kml: format == "kml",
                kmz: format == "kmz",
                geojson: format == "geojson",
                geotiff: format == "geotiff",
            };
            request.overwrite = overwrite;
            for output in request.planned_paths(archive.is_some())? {
                separate_output(&path, &output)?;
                if let Some(archive) = &archive {
                    separate_output(archive, &output)?;
                }
            }
            let artifact = if let Some(path) = archive {
                let artifact = h::coverage_archive::load(&path, &control)?;
                sessions.with(&id, |s| artifact.validate_export_binding(s, &engine))??;
                Some(artifact)
            } else {
                if sessions.with(&id, |s| {
                    s.mesh.nodes().filter(|n| n.enabled).take(2).count()
                })? == 2
                {
                    h::links::run_solve(&engine, &sessions, &id, &ctx)?;
                }
                None
            };
            let report = sessions.with(&id, |s| {
                h::export::export_cancellable(s, artifact.as_ref(), &request, &control)
            })??;
            json!(report)
        }
        Operation::Sites {
            bounds,
            grid,
            mhz,
            top,
        } => {
            let mut search = h::SiteSearch::new(bounds, mhz);
            search.resolution_m = grid.resolution;
            search.range_m = grid.range;
            search.keep_best = top;
            search.use_gpu = engine.gpu().is_some();
            json!(h::sites::run_search(&engine, &search, &ctx)?)
        }
        Operation::Prepare {
            bounds,
            grid,
            check,
        } => {
            let (west, south, east, north) = bounds.as_engine_tuple();
            let request = offline_task::Requirements {
                geometry: offline_task::Geometry::SiteFinder {
                    bounds: RasterBounds {
                        west,
                        south,
                        east,
                        north,
                    },
                    range_m: grid.range,
                    resolution_m: grid.resolution,
                    refinement: 0,
                    targets: Vec::new(),
                    target_sampling: None,
                },
                ..Default::default()
            };
            let check_only = check || engine.is_offline();
            let report = if check_only {
                offline_task::check(
                    &request,
                    engine.terrain(),
                    engine.land_cover(),
                    engine.population(),
                    &control,
                )
            } else {
                offline_task::prepare(
                    &request,
                    engine.terrain(),
                    engine.land_cover(),
                    engine.population(),
                    &control,
                )
            }?;
            let mut result = json!(report);
            result["check_only"] = json!(check_only);
            result["summary"] = json!(match (report.ready, report.capped) {
                (_, true) => "Probe limit reached. Readiness remains unknown.",
                (true, _) => "Required data are cached for the sampled area.",
                _ => "Some required data are unavailable.",
            });
            result
        }
    };
    if engine.is_offline()
        && value.get("check_only").is_none()
        && value.get("conflicts_checked").is_none()
    {
        value["terrain_notice"] = json!(
            "Uncached paths may use fallback elevations. Check source readiness before relying on predictions."
        );
    }
    value["offline"] = json!(engine.is_offline());
    Ok(value)
}
