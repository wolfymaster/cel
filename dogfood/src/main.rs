use std::path::PathBuf;
use std::process::ExitCode;

use dogfood::{Error, apply, check, layer};

const USAGE: &str = "usage: dogfood check <dir> | apply <dir> <ops.json> | layer <base-dir> <branch-dir>";

fn run(args: &[String]) -> Result<ExitCode, Error> {
    let paths: Vec<PathBuf> = args.iter().skip(1).map(PathBuf::from).collect();
    match (args.first().map(String::as_str), paths.as_slice()) {
        (Some("check"), [dir]) => {
            let report = check(dir)?;
            print!("{report}");
            Ok(if report.is_clean() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
        }
        (Some("apply"), [dir, ops]) => {
            println!("applied {} ops", apply(dir, ops)?);
            Ok(ExitCode::SUCCESS)
        }
        (Some("layer"), [base, branch]) => {
            print!("{}", layer(base, branch)?);
            Ok(ExitCode::SUCCESS)
        }
        _ => Err(Error::Usage(USAGE.to_owned())),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}
