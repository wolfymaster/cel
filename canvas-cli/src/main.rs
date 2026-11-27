//! The `canvas` command line tool.

use std::process::ExitCode;

use canvas_cli::{Cli, Reporter, run};
use clap::Parser;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let reporter = Reporter::stderr();
    let mut out = std::io::stdout().lock();
    match run(&cli, &mut out, &reporter) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            reporter.error(&e.to_string());
            ExitCode::from(e.exit_code())
        }
    }
}
