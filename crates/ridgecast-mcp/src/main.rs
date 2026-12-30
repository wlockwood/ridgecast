//! The RidgeCast MCP server.
//!
//! Speaks the Model Context Protocol over stdin and stdout, exposing RidgeCast's
//! terrain, propagation and network-planning engine to an AI client.
//!
//! Anything written to stdout that is not a protocol message corrupts the
//! session, so diagnostics go to stderr.

use ridgecast_engine::headless::launch;
use std::process::ExitCode;

mod params;
mod paths;
mod server;

use server::{RidgeCastServer, ServerOptions};
use std::path::PathBuf;

const USAGE: &str = "\
RidgeCast MCP server — exposes RidgeCast's planning engine over the Model Context Protocol.

Usage: ridgecast-mcp [options]

Options:
      --allow-dir <PATH>       Directory allowed for file operations. Repeatable.
                               When set, any file or directory path passed to a
                               tool must sit inside one of these directories.
                               Defaults to the current working directory.
      --cache-dir <PATH>       Terrain, land-cover and population cache root.
                               Defaults to the same location the desktop
                               application uses, so downloads are shared.
      --offline                Never download. Anything not already cached is
                               reported as unavailable rather than guessed at.
      --gpu                    Try to use GPU acceleration where it applies.
      --limitation-log <PATH>  Where to append limitation reports.
                               Defaults to docs/review/mcp-limitations.md
                               relative to the working directory.
      --workspace <DIR>        Folder to read terrain_config.json and
                               landcover_sources.json from. Those choose
                               download mirrors and local raster sources.
                               Defaults to the working directory, as the
                               desktop application does; name a trusted
                               folder when starting somewhere you do not
                               control.
  -h, --help                   Print this message.
  -V, --version                Print the matching engine build identity.

The server speaks MCP on stdin/stdout and never loads a network on its own: a
client must name a file to work on.
";

fn main() -> ExitCode {
    let args = match launch::arguments() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(launch::USAGE_ERROR);
        }
    };
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("RidgeCast MCP {}", ridgecast_engine::version::short());
        return ExitCode::SUCCESS;
    }
    match parse_arguments(args.into_iter()) {
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(launch::USAGE_ERROR)
        }
        Ok(None) => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(Some(options)) => match run(options) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error:#}");
                ExitCode::FAILURE
            }
        },
    }
}

fn run(options: ServerOptions) -> anyhow::Result<()> {
    ridgecast_engine::installation::startup_guard().map_err(anyhow::Error::msg)?;
    // Deliberately not `crate::engine::terrain::register_main_thread()`. A
    // registered thread skips terrain downloads and solves links serially, so a
    // headless server that registered would silently return empty results.

    // Built before the runtime starts, not inside it. Bringing up the managers
    // touches `reqwest::blocking`, which panics if it finds a surrounding tokio
    // context.
    let server = RidgeCastServer::new(options).map_err(anyhow::Error::msg)?;
    eprintln!(
        "RidgeCast MCP {} ready; cache root {}",
        ridgecast_engine::version::short(),
        server.state().engine.cache_root().display()
    );
    // Said out loud because these files steer where downloads come from, and a
    // working directory picked up by accident is otherwise invisible.
    let engine = &server.state().engine;
    let loaded = engine.workspace_config_files();
    if loaded.is_empty() {
        eprintln!(
            "no workspace configuration in {}; using built-in data sources",
            engine.workspace().display()
        );
    }
    for file in loaded {
        eprintln!("workspace configuration loaded from {}", file.display());
    }
    if engine.offline_is_locked() {
        eprintln!("offline: downloads are off and cannot be re-enabled by a client");
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(server))
}

/// Serves MCP over stdio until the client disconnects or Ctrl-C arrives.
async fn serve(server: RidgeCastServer) -> anyhow::Result<()> {
    use rmcp::ServiceExt;

    let service = server
        .clone()
        .serve(rmcp::transport::stdio())
        .await
        .inspect_err(|error| eprintln!("could not start the MCP server: {error}"))?;

    let quit = service.waiting();
    tokio::select! {
        outcome = quit => {
            outcome?;
        }
        // Ctrl-C leaves running jobs holding terrain downloads; cancelling them
        // lets their threads notice and stop rather than being killed mid-write
        // into the tile cache.
        _ = tokio::signal::ctrl_c() => {
            eprintln!("interrupted; cancelling running operations");
            server.state().jobs.cancel_all();
        }
    }
    Ok(())
}

/// Parses the command line. `Ok(None)` means help was requested.
fn parse_arguments(
    arguments: impl Iterator<Item = String>,
) -> anyhow::Result<Option<ServerOptions>> {
    let mut options = ServerOptions::default();
    let mut arguments = arguments;
    while let Some(argument) = arguments.next() {
        if options
            .engine
            .parse_flag(&argument, &mut arguments)
            .map_err(anyhow::Error::msg)?
        {
            continue;
        }
        match argument.as_str() {
            "-h" | "--help" => return Ok(None),
            "--allow-dir" | "--limitation-log" => {
                let path = PathBuf::from(
                    launch::value(&mut arguments, &argument).map_err(anyhow::Error::msg)?,
                );
                if argument == "--allow-dir" {
                    options.allowed_dirs.push(path);
                } else {
                    options.limitation_log = Some(path);
                }
            }
            other => {
                anyhow::bail!("unrecognised argument {other:?}. Run with --help for usage.");
            }
        }
    }
    Ok(Some(options))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> anyhow::Result<Option<ServerOptions>> {
        parse_arguments(arguments.iter().map(|argument| argument.to_string()))
    }

    #[test]
    fn the_default_invocation_is_online_with_shared_caches() {
        let options = parse(&[]).unwrap().expect("not help");
        assert_eq!(
            options.engine.access,
            ridgecast_engine::headless::NetworkAccess::Online
        );
        assert!(!options.engine.use_gpu);
        assert!(options.allowed_dirs.is_empty());
        assert!(options.engine.cache_dir.is_none());
        assert!(options.limitation_log.is_none());
        assert!(options.engine.workspace.is_none());
    }

    #[test]
    fn every_flag_is_recognised() {
        let options = parse(&[
            "--offline",
            "--gpu",
            "--allow-dir",
            "/tmp/allowed1",
            "--allow-dir",
            "/tmp/allowed2",
            "--cache-dir",
            "/tmp/cache",
            "--limitation-log",
            "/tmp/gaps.md",
            "--workspace",
            "/tmp/workspace",
        ])
        .unwrap()
        .expect("not help");
        assert_eq!(
            options.engine.access,
            ridgecast_engine::headless::NetworkAccess::Offline
        );
        assert!(options.engine.use_gpu);
        assert_eq!(
            options.allowed_dirs,
            vec![
                PathBuf::from("/tmp/allowed1"),
                PathBuf::from("/tmp/allowed2")
            ]
        );
        assert_eq!(options.engine.cache_dir, Some(PathBuf::from("/tmp/cache")));
        assert_eq!(options.limitation_log, Some(PathBuf::from("/tmp/gaps.md")));
        assert_eq!(
            options.engine.workspace,
            Some(PathBuf::from("/tmp/workspace"))
        );
    }

    #[test]
    fn help_is_reported_as_no_options() {
        assert!(parse(&["--help"]).unwrap().is_none());
        assert!(parse(&["-h"]).unwrap().is_none());
    }

    #[test]
    fn a_flag_missing_its_value_is_an_error_not_a_silent_default() {
        assert!(parse(&["--allow-dir"]).is_err());
        assert!(parse(&["--cache-dir"]).is_err());
        assert!(parse(&["--limitation-log"]).is_err());
        assert!(parse(&["--workspace"]).is_err());
    }

    #[test]
    fn an_unknown_flag_points_at_the_help() {
        let error = parse(&["--turbo"]).unwrap_err().to_string();
        assert!(error.contains("--help"), "{error}");
    }
}
