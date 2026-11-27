//! usage: rule-spec <rules.json> <path/to/.canvas> [--plant-bug]
//! Prints the violations as JSON; exits 1 when there are any, 2 on failure.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use rule_spec::{Plant, Spec, check, load};

fn run(spec: &str, dir: &str, plant: Plant) -> Result<bool, String> {
    let spec = Spec::read(&PathBuf::from(spec)).map_err(|e| e.to_string())?;
    let model = load(&PathBuf::from(dir)).map_err(|e| e.to_string())?;
    let started = Instant::now();
    let violations = check(&spec, &model, plant);
    let elapsed = started.elapsed();
    let json = serde_json::to_string_pretty(&violations).map_err(|e| e.to_string())?;
    println!("{json}");
    eprintln!(
        "rust: {:.3}ms, {} nodes, {} edges",
        elapsed.as_secs_f64() * 1000.0,
        model.nodes.len(),
        model.edges.len()
    );
    Ok(!violations.is_empty())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (spec, dir, plant) = match args.as_slice() {
        [spec, dir] => (spec, dir, Plant::None),
        [spec, dir, flag] if flag == "--plant-bug" => (spec, dir, Plant::NearestOwner),
        _ => {
            eprintln!("usage: rule-spec <rules.json> <path/to/.canvas> [--plant-bug]");
            return ExitCode::from(2);
        }
    };
    match run(spec, dir, plant) {
        Ok(true) => ExitCode::from(1),
        Ok(false) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("rule-spec: {err}");
            ExitCode::from(2)
        }
    }
}
