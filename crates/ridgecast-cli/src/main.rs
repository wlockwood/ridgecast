//! Single-job automation over the same engine and calculation workers as MCP.
mod args;
mod commands;

use ridgecast_engine::headless::{JobState, JobStore, launch};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    process::ExitCode,
    time::Duration,
};

fn main() -> ExitCode {
    let raw = match launch::arguments() {
        Ok(v) => v,
        Err(e) => return error(e, false, launch::USAGE_ERROR),
    };
    let json = raw.iter().any(|arg| arg == "--json");
    if raw
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        return output(args::HELP);
    }
    if matches!(raw.first().map(String::as_str), Some("--version" | "-V")) {
        return output(&format!(
            "RidgeCast CLI {}",
            ridgecast_engine::version::short()
        ));
    }
    let args = match args::parse(raw.into_iter()) {
        Ok(a) => a,
        Err(msg) => return error(msg, json, launch::USAGE_ERROR),
    };
    match execute(args) {
        Ok(Some(v)) => {
            if json {
                output(&v.to_string())
            } else {
                output(&summary(&v))
            }
        }
        Ok(None) => error("Interrupted".into(), json, launch::INTERRUPTED),
        Err(e) => error(e, json, 1),
    }
}

fn output(s: &str) -> ExitCode {
    match writeln!(io::stdout().lock(), "{s}") {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn error(msg: String, as_json: bool, status: u8) -> ExitCode {
    if as_json {
        let _ = output(&json!({"error":msg,"exit_code":status}).to_string());
    } else {
        let _ = writeln!(io::stderr().lock(), "RidgeCast CLI error — {msg}");
    }
    ExitCode::from(status)
}

fn summary(value: &Value) -> String {
    let mut lines = vec![value["summary"].as_str().unwrap_or("Completed").to_owned()];
    if value["offline"] == true {
        lines.push("Work Offline was active.".into());
    }
    if let Some(notice) = value["terrain_notice"].as_str() {
        lines.push(notice.to_owned());
    }
    if let Some(count) = value["unavailable_cells"].as_u64().filter(|&n| n > 0) {
        lines.push(format!(
            "{count} cells lacked terrain. Treat those cells as unknown."
        ));
    }
    if let Some(path) = value["file"].as_str() {
        lines.push(format!("Wrote {path}"));
    }
    for key in ["notes", "warnings", "created_files", "rows", "candidates"] {
        for row in value[key].as_array().into_iter().flatten() {
            lines.push(match key {
                "created_files" => format!("Wrote {}", row["path"].as_str().unwrap_or_default()),
                "rows" => format!(
                    "{} — {}. {}",
                    row["dataset"].as_str().unwrap_or_default(),
                    row["status"].as_str().unwrap_or_default(),
                    row["note"].as_str().unwrap_or_default()
                ),
                "candidates" => format!(
                    "#{}  {}, {}  score {}",
                    row["rank"], row["lat"], row["lon"], row["score"]
                ),
                _ => row.as_str().unwrap_or_default().to_owned(),
            });
        }
    }
    lines.join("\n")
}

fn execute(args: args::Args) -> Result<Option<Value>, String> {
    ridgecast_engine::installation::startup_guard()?;
    // Keep the engine's blocking HTTP client and its destructor outside the
    // async runtime. The current thread only polls completion and Ctrl-C.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let jobs = JobStore::new();
    let id = jobs.spawn("cli", "RidgeCast CLI", move |ctx| commands::run(args, ctx))?;
    runtime.block_on(async {
        let signal = tokio::signal::ctrl_c();
        tokio::pin!(signal);
        let mut listening = true;
        loop {
            match jobs.report(&id)?.state {
                JobState::Running { .. } => {}
                JobState::Succeeded { result } => return Ok(Some(result)),
                JobState::Failed { error } => return Err(error),
                JobState::Cancelled { .. } => return Ok(None),
            }
            tokio::select! {
                _=tokio::time::sleep(Duration::from_millis(40))=>{},
                result=&mut signal, if listening=>{
                    listening=false;
                    if result.is_ok(){jobs.cancel_all();}
                }
            }
        }
    })
}
