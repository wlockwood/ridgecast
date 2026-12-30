//! Strict, command-specific arguments. Reject unused options before opening a cache.
use ridgecast_engine::headless::launch::local_path;
use ridgecast_engine::headless::{
    Bounds, EngineOptions,
    analyze::{AnalysisKind, RouteGoal},
    launch::value,
};
use std::{collections::BTreeMap, path::PathBuf};

pub const HELP:&str = "RidgeCast CLI
  ridgecast-cli starter mountain|urban|coastal --out NEW_DIRECTORY
  ridgecast-cli optimize NETWORK [--request JSON] [--inventory FILE.csv]
  ridgecast-cli channels NETWORK --pool JSON [--out COPY.ridgecast]
  ridgecast-cli links NETWORK [--csv FILE]
  ridgecast-cli coverage NETWORK [--node ID_OR_NAME | --project] [--archive FILE.rccov]
  ridgecast-cli analyze NETWORK [--kind critical_nodes] [--from NODE --to NODE] [--goal lowest_latency]
  ridgecast-cli export NETWORK --out DIR [--name STEM] [--format geojson|kml|kmz|geotiff] [--archive FILE.rccov]
  ridgecast-cli site-finder --bounds WEST,SOUTH,EAST,NORTH [--frequency MHz] [--top N]
  ridgecast-cli offline-prep --bounds WEST,SOUTH,EAST,NORTH [--check]

The optimize and channels commands are experimental. Verify their results.

All commands accept --offline, --workspace DIR, --cache-dir DIR, --gpu and --json.
Coverage and area commands accept --resolution METRES and --range METRES.
Use --overwrite to replace named outputs. Analyze and vector export solve links first.
Analysis kinds include critical_nodes, critical_links, backbone_connectivity, best_route,
independent_routes and full_n_minus_one. Routes require --from and --to.
Offline preparation checks the cache when offline. Omit --check to fetch missing data online.";

#[derive(Debug)]
pub struct Args {
    pub engine: EngineOptions,
    pub operation: Operation,
    pub overwrite: bool,
}

#[derive(Debug)]
pub enum Operation {
    Starter {
        scenario: ridgecast_engine::starter::Scenario,
        out: PathBuf,
    },
    Optimize {
        path: PathBuf,
        request: Box<ridgecast_engine::portfolio::Request>,
        inventory: Option<PathBuf>,
    },
    Channels {
        path: PathBuf,
        pool: ridgecast_engine::analysis::channels::Pool,
        out: Option<PathBuf>,
    },
    Links {
        path: PathBuf,
        csv: Option<PathBuf>,
    },
    Coverage {
        path: PathBuf,
        node: Option<String>,
        grid: Option<Grid>,
        archive: Option<PathBuf>,
    },
    Analyze {
        path: PathBuf,
        kind: AnalysisKind,
        endpoints: Option<(String, String)>,
        goal: Option<RouteGoal>,
    },
    Export {
        path: PathBuf,
        dir: PathBuf,
        name: String,
        format: String,
        archive: Option<PathBuf>,
    },
    Sites {
        bounds: Bounds,
        grid: Grid,
        mhz: f64,
        top: usize,
    },
    Prepare {
        bounds: Bounds,
        grid: Grid,
        check: bool,
    },
}

#[derive(Debug)]
pub struct Grid {
    pub resolution: f64,
    pub range: f64,
}

struct Options(BTreeMap<String, String>);
impl Options {
    fn take(&mut self, key: &str) -> Option<String> {
        self.0.remove(key)
    }
    fn required(&mut self, key: &str) -> Result<String, String> {
        self.take(key).ok_or_else(|| format!("{key} is required"))
    }
    fn bounds(&mut self) -> Result<Bounds, String> {
        let raw = self.required("--bounds")?;
        let coords = raw
            .split(',')
            .map(|s| number("--bounds", s.trim()))
            .collect::<Result<Vec<_>, _>>()?;
        let [min_lon, min_lat, max_lon, max_lat] = coords
            .try_into()
            .map_err(|_| "Expected WEST,SOUTH,EAST,NORTH")?;
        let bounds = Bounds {
            min_lon,
            min_lat,
            max_lon,
            max_lat,
        };
        bounds.validate()?;
        Ok(bounds)
    }
    fn numeric(&mut self, key: &str, default: f64) -> Result<f64, String> {
        self.take(key).map_or(Ok(default), |s| number(key, &s))
    }
    fn grid(&mut self) -> Result<Grid, String> {
        let resolution = self.numeric("--resolution", 100.)?;
        let range = self.numeric("--range", 8000.)?;
        if !(1.0..=50_000.).contains(&resolution) || !(1.0..=500_000.).contains(&range) {
            return Err("Use 1–50000 m resolution and 1–500000 m range. Individual operations may require smaller extents.".into());
        }
        Ok(Grid { resolution, range })
    }
    fn path(&mut self, key: &str, extension: &str) -> Result<Option<PathBuf>, String> {
        let path = self.take(key).map(local_path).transpose()?;
        if path.as_ref().is_some_and(|p| {
            !p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case(extension))
        }) {
            return Err(format!("{key} expects a .{extension} file"));
        }
        Ok(path)
    }
}

fn number(key: &str, s: &str) -> Result<f64, String> {
    s.parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .ok_or_else(|| format!("{key} needs a finite number"))
}

pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut engine = EngineOptions::default();
    let mut opts = Options(BTreeMap::new());
    let mut positional = Vec::new();
    while let Some(arg) = args.next() {
        if engine.parse_flag(&arg, &mut args)? || arg == "--json" {
            continue;
        }
        if !arg.starts_with('-') {
            positional.push(arg);
            continue;
        }
        let v = match arg.as_str() {
            "--project" | "--overwrite" | "--check" => String::new(),
            "--resolution" | "--range" | "--node" | "--csv" | "--bounds" | "--frequency"
            | "--top" | "--format" | "--archive" | "--name" | "--out" | "--kind" | "--from"
            | "--to" | "--request" | "--inventory" | "--pool" | "--goal" => value(&mut args, &arg)?,
            _ => return Err(format!("Unknown flag {arg}")),
        };
        if opts.0.insert(arg.clone(), v).is_some() {
            return Err(format!("Repeated {arg}"));
        }
    }
    let mut words = positional.into_iter();
    let command = words.next().ok_or("Choose a command")?;
    let mut network = || {
        words
            .next()
            .filter(|s| !s.trim().is_empty())
            .map(local_path)
            .transpose()?
            .ok_or_else(|| "Provide a network file".to_owned())
    };
    let operation = match command.as_str() {
        "starter" => {
            let slug = words.next().ok_or("Choose mountain, urban or coastal")?;
            let scenario = ridgecast_engine::starter::Scenario::ALL
                .into_iter()
                .find(|s| s.slug() == slug)
                .ok_or("Choose mountain, urban or coastal")?;
            Operation::Starter {
                scenario,
                out: local_path(opts.required("--out")?)?,
            }
        }
        "optimize" => Operation::Optimize {
            path: network()?,
            request: serde_json::from_str(&opts.take("--request").unwrap_or_else(|| "{}".into()))
                .map_err(|e| format!("Invalid optimization request: {e}"))?,
            inventory: opts.path("--inventory", "csv")?,
        },
        "channels" => Operation::Channels {
            path: network()?,
            pool: serde_json::from_str(&opts.required("--pool")?)
                .map_err(|e| format!("Invalid channel pool: {e}"))?,
            out: opts.take("--out").map(local_path).transpose()?,
        },
        "links" => Operation::Links {
            path: network()?,
            csv: opts.path("--csv", "csv")?,
        },
        "coverage" => {
            let project = opts.take("--project").is_some();
            let node = if project { None } else { opts.take("--node") };
            let grid = if project { None } else { Some(opts.grid()?) };
            Operation::Coverage {
                path: network()?,
                node,
                grid,
                archive: opts.path("--archive", "rccov")?,
            }
        }
        "analyze" => {
            let kind = match opts.take("--kind") {
                None => AnalysisKind::CriticalNodes,
                Some(s) => AnalysisKind::from_slug(&s)
                    .filter(|k| {
                        matches!(
                            k,
                            AnalysisKind::CriticalNodes
                                | AnalysisKind::CriticalLinks
                                | AnalysisKind::BackboneConnectivity
                                | AnalysisKind::BestRoute
                                | AnalysisKind::IndependentRoutes
                                | AnalysisKind::FullNMinusOne
                        )
                    })
                    .ok_or("Unsupported analysis kind")?,
            };
            let mut goal = None;
            let endpoints = if kind.needs_endpoints() {
                goal = opts
                    .take("--goal")
                    .map(|g| RouteGoal::from_slug(&g).ok_or("Unknown route goal"))
                    .transpose()?;
                Some((opts.required("--from")?, opts.required("--to")?))
            } else {
                None
            };
            Operation::Analyze {
                path: network()?,
                kind,
                endpoints,
                goal,
            }
        }
        "export" => {
            let format = opts.take("--format").unwrap_or_else(|| "geojson".into());
            if !matches!(format.as_str(), "geojson" | "kmz" | "kml" | "geotiff") {
                return Err("Unsupported export format".into());
            }
            let archive = if format == "geotiff" {
                Some(
                    opts.path("--archive", "rccov")?
                        .ok_or("GeoTIFF needs --archive")?,
                )
            } else {
                None
            };
            Operation::Export {
                path: network()?,
                dir: local_path(opts.required("--out")?)?,
                name: opts.take("--name").unwrap_or_else(|| "ridgecast".into()),
                format,
                archive,
            }
        }
        "site-finder" => Operation::Sites {
            bounds: opts.bounds()?,
            grid: opts.grid()?,
            mhz: opts.numeric("--frequency", 915.)?,
            top: opts
                .take("--top")
                .map_or(Ok(15), |s| s.parse().map_err(|_| "Expected integer --top"))?,
        },
        "offline-prep" => Operation::Prepare {
            bounds: opts.bounds()?,
            grid: opts.grid()?,
            check: opts.take("--check").is_some(),
        },
        _ => return Err(format!("Unknown command {command}")),
    };
    let overwrite = matches!(
        operation,
        Operation::Channels { out: Some(_), .. }
            | Operation::Links { csv: Some(_), .. }
            | Operation::Coverage {
                archive: Some(_),
                ..
            }
            | Operation::Export { .. }
    ) && opts.take("--overwrite").is_some();
    if let Some(arg) = words.next().or_else(|| opts.0.into_keys().next()) {
        return Err(format!("{arg} is not valid for this invocation"));
    }
    Ok(Args {
        engine,
        operation,
        overwrite,
    })
}
