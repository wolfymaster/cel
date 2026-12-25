//! `cel serve`: the server library over this repository, in repo mode.

use std::time::Duration;

use cel_app::StoreEnv;
use cel_server::{Cli as ServerCli, ServerConfig};
use clap::Parser;
use tokio::signal::unix::{SignalKind, signal};

use crate::cli::{Cli, ServeArgs};
use crate::error::Error;
use crate::repo::Repo;
use crate::report::Reporter;

/// Program name the server's own parser reports in its usage errors.
const SERVER_PROGRAM: &str = "cel serve";
/// How long exit waits for blocking threads (a repository refresh in flight) once the server has
/// stopped; every git call has its own deadline, so this only bounds a stuck one.
const RUNTIME_EXIT_GRACE: Duration = Duration::from_secs(5);

/// The server configuration for `args` over `repo`, with the store the command line chose
/// (`--repo` keeps the model in the project's own `.cel/`; otherwise `--store`, the project's
/// cel.toml or the user's stores.toml decide, as for every command). The options are handed to
/// the server's own command line parser and validation, so defaults and bounds live in one place.
pub fn server_config(repo: &Repo, cli: &Cli, args: &ServeArgs, env: &StoreEnv) -> Result<ServerConfig, Error> {
    let project_flag = if cli.repo.is_some() { "--repo" } else { "--project" };
    let mut argv: Vec<String> =
        vec![SERVER_PROGRAM.to_string(), project_flag.to_string(), repo.toplevel().display().to_string()];
    for (flag, value) in [("--store", &cli.store), ("--branch", &cli.branch)] {
        if let Some(value) = value {
            argv.extend([flag.to_string(), value.clone()]);
        }
    }
    parse_server_args(argv, args, env)
}

/// The server configuration that serves every project in the user's registry, which the server
/// reads itself and keeps following while it runs.
pub fn registry_config(args: &ServeArgs, env: &StoreEnv) -> Result<ServerConfig, Error> {
    parse_server_args(vec![SERVER_PROGRAM.to_string(), "--registry".to_string()], args, env)
}

/// Adds the options of `args` to `argv` and hands the lot to the server's own parser.
fn parse_server_args(mut argv: Vec<String>, args: &ServeArgs, env: &StoreEnv) -> Result<ServerConfig, Error> {
    for (flag, value) in [
        ("--bind", &args.bind),
        ("--poll-interval", &args.poll_interval),
        ("--default-branch", &args.default_branch),
        ("--fetch-interval", &args.fetch_interval),
        ("--layer-store", &args.layer_store),
    ] {
        if let Some(value) = value {
            argv.extend([flag.to_string(), value.clone()]);
        }
    }
    for (flag, on) in [
        ("--include-remote", args.include_remote),
        ("--include-working-tree", args.include_working_tree),
        ("--include-worktrees", args.include_worktrees),
        ("--sync", args.sync),
    ] {
        if on {
            argv.push(flag.to_string());
        }
    }
    let server_cli = ServerCli::try_parse_from(argv).map_err(|e| Error::Usage(e.to_string()))?;
    Ok(ServerConfig::from_cli(server_cli, env.clone())?)
}

/// Serves until SIGINT or SIGTERM, then shuts down gracefully.
pub fn serve(config: &ServerConfig, reporter: &Reporter) -> Result<(), Error> {
    cel_server::init_tracing()?;
    let runtime = tokio::runtime::Runtime::new().map_err(Error::Runtime)?;
    let outcome = runtime.block_on(async {
        let mut sigint = signal(SignalKind::interrupt()).map_err(Error::Runtime)?;
        let mut sigterm = signal(SignalKind::terminate()).map_err(Error::Runtime)?;
        let prepared = cel_server::prepare(config).await?;
        reporter.note(&format!("serving on http://{}/", prepared.local_addr()?));
        let stop = async move {
            tokio::select! {
                _ = sigint.recv() => {}
                _ = sigterm.recv() => {}
            }
            reporter.note("shutting down");
        };
        Ok::<(), Error>(prepared.serve(stop).await?)
    });
    runtime.shutdown_timeout(RUNTIME_EXIT_GRACE);
    outcome
}
