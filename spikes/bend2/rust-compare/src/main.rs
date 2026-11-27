//! usage: rules-compare <predicates|datalog> <path/to/.canvas>
//! Prints the violation list as JSON; exits 1 when there are violations, 2 on failure.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use rules_compare::{datalog, load, predicates, report};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let [_, engine, dir] = args.as_slice() else {
        eprintln!("usage: rules-compare <predicates|datalog> <path/to/.canvas>");
        return ExitCode::from(2);
    };
    let checker = match engine.as_str() {
        "predicates" => predicates::check,
        "datalog" => datalog::check,
        other => {
            eprintln!("unknown engine {other}");
            return ExitCode::from(2);
        }
    };
    let (model, max_children) = match load(&PathBuf::from(dir)) {
        Ok(loaded) => loaded,
        Err(err) => {
            eprintln!("rules-compare: {err}");
            return ExitCode::from(2);
        }
    };
    let started = Instant::now();
    let hits = checker(&model, max_children);
    let elapsed = started.elapsed();
    let violations = match report(&model, hits) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("rules-compare: {err}");
            return ExitCode::from(2);
        }
    };
    match serde_json::to_string_pretty(&violations) {
        Ok(json) => println!("{json}"),
        Err(err) => {
            eprintln!("rules-compare: {err}");
            return ExitCode::from(2);
        }
    }
    eprintln!(
        "{engine}: {:.3}ms, {} nodes, {} edges",
        elapsed.as_secs_f64() * 1000.0,
        model.nodes.len(),
        model.edges.len()
    );
    if violations.is_empty() { ExitCode::SUCCESS } else { ExitCode::from(1) }
}
