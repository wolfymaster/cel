use std::process::ExitCode;
use std::time::Duration;

use canvas_app::StoreEnv;
use canvas_server::{Cli, ServerConfig, ServerError};
use clap::Parser;
use tokio::signal::unix::{SignalKind, signal};

const EXIT_FAILURE: u8 = 1;
const EXIT_USAGE: u8 = 2;
/// How long exit waits for blocking threads (a repository refresh in flight) once the server has
/// stopped. Each git call has its own deadline, so this only bounds how long a stuck one can hold
/// the process.
const RUNTIME_EXIT_GRACE: Duration = Duration::from_secs(5);

fn main() -> ExitCode {
    // Arguments first, so `--help` and usage errors work whatever `RUST_LOG` holds.
    let cli = Cli::parse();
    if let Err(error) = canvas_server::init_tracing() {
        eprintln!("error: {error}");
        return ExitCode::from(EXIT_USAGE);
    }
    let config = match ServerConfig::from_cli(cli, StoreEnv::from_process()) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: cannot start the async runtime: {error}");
            return ExitCode::from(EXIT_FAILURE);
        }
    };
    let outcome = runtime.block_on(serve(config));
    runtime.shutdown_timeout(RUNTIME_EXIT_GRACE);
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

async fn serve(config: ServerConfig) -> Result<(), ServerError> {
    let mut sigint = signal(SignalKind::interrupt()).map_err(ServerError::Serve)?;
    let mut sigterm = signal(SignalKind::terminate()).map_err(ServerError::Serve)?;
    let stop = async move {
        tokio::select! {
            _ = sigint.recv() => {}
            _ = sigterm.recv() => {}
        }
        tracing::info!("shutting down");
    };
    canvas_server::run(config, stop).await
}
