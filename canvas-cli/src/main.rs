//! The `canvas` command line tool.

use std::process::ExitCode;

use canvas_app::{Services, StoreEnv};
use canvas_cli::{Cli, Reporter, run};
use clap::Parser;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let reporter = Reporter::stderr();
    let services = match Services::system() {
        Ok(services) => services,
        Err(e) => {
            reporter.error(&e.to_string());
            return ExitCode::FAILURE;
        }
    };
    let mut out = std::io::stdout().lock();
    let env = StoreEnv::from_process();
    match run(&cli, &mut out, &reporter, services, &env) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            reporter.error(&e.to_string());
            ExitCode::from(e.exit_code())
        }
    }
}
