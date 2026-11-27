//! Stdio MCP server over a live canvas app. Stdout is the protocol channel, so logs go to stderr.

use std::process::ExitCode;
use std::sync::Arc;

use canvas_app::{AppConfig, Error as AppError, NamedSource, SourceSpec, live_app};
use canvas_mcp::LiveMcp;
use clap::Parser;
use rmcp::ServiceExt;
use rmcp::service::{ServerInitializeError, ServiceError};
use thiserror::Error;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(about = "Serve the layered architecture canvas over MCP on stdio")]
struct Args {
    /// Where the base model (main) comes from: a directory holding `.canvas/`, or `<repo>@<rev>`.
    #[arg(long, value_name = "SOURCE")]
    base: SourceSpec,
    /// A drafting layer to load at startup; repeatable.
    #[arg(long = "layer", value_name = "NAME=SOURCE")]
    layers: Vec<NamedSource>,
}

#[derive(Debug, Error)]
enum StartupError {
    #[error(transparent)]
    App(#[from] AppError),
    #[error("installing signal handler: {0}")]
    Signal(#[source] std::io::Error),
    #[error("MCP handshake failed: {0}")]
    Handshake(#[from] Box<ServerInitializeError>),
    #[error("MCP session ended abnormally: {0}")]
    Session(#[from] tokio::task::JoinError),
    #[error("MCP shutdown failed: {0}")]
    Shutdown(#[from] ServiceError),
}

async fn shutdown_signal(mut sigterm: Signal) {
    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("interrupted"),
        _ = sigterm.recv() => tracing::info!("terminated"),
    }
}

async fn run(args: Args) -> Result<(), StartupError> {
    let app = Arc::new(live_app(&args.base, &args.layers, AppConfig::default())?);
    let shutdown = shutdown_signal(signal(SignalKind::terminate()).map_err(StartupError::Signal)?);
    tokio::pin!(shutdown);
    // The handshake waits on the client, so it must be interruptible too.
    let running = tokio::select! {
        served = LiveMcp::new(app).serve(rmcp::transport::stdio()) => served.map_err(Box::new)?,
        () = &mut shutdown => return Ok(()),
    };
    let token = running.cancellation_token();
    let waiting = running.waiting();
    tokio::pin!(waiting);
    tokio::select! {
        quit = &mut waiting => {
            tracing::info!(?quit, "client closed the session");
            quit?;
        }
        () = &mut shutdown => {
            token.cancel();
            waiting.await?;
        }
    }
    Ok(())
}

/// Log filter used when `RUST_LOG` is unset.
const DEFAULT_LOG_FILTER: &str = "info";

/// Reads `RUST_LOG`, failing on a value that is set but invalid so a typo is not silently ignored.
fn log_filter() -> Result<EnvFilter, String> {
    match std::env::var("RUST_LOG") {
        Ok(spec) => EnvFilter::try_new(&spec).map_err(|e| format!("invalid RUST_LOG {spec:?}: {e}")),
        Err(std::env::VarError::NotPresent) => Ok(EnvFilter::new(DEFAULT_LOG_FILTER)),
        Err(std::env::VarError::NotUnicode(_)) => Err("RUST_LOG is not valid UTF-8".to_owned()),
    }
}

fn main() -> ExitCode {
    let filter = match log_filter() {
        Ok(filter) => filter,
        Err(message) => {
            // No logger exists yet; stderr is free because stdout carries the protocol.
            eprintln!("canvas-mcp: {message}");
            return ExitCode::FAILURE;
        }
    };
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).with_ansi(false).init();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(%error, "could not start the async runtime");
            return ExitCode::FAILURE;
        }
    };
    let code = match runtime.block_on(run(Args::parse())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "canvas-mcp failed");
            ExitCode::FAILURE
        }
    };
    // The stdio transport parks a blocking thread on stdin, which a signal cannot interrupt; a
    // normal runtime drop would wait for it forever.
    runtime.shutdown_background();
    code
}
