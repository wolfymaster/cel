//! Differential test against the real woofx3 model. The expected files come from an independent
//! implementation (the Bend/Rust spike), not from this engine's output. `expected-injected*.json`
//! are the spike's results with `invariant_id` rewritten to null for the five generic rules (rules
//! no invariant links to report no invariant). Never regenerate them from this engine.

use std::collections::BTreeSet;
use std::path::Path;

use crate::common::*;
use canvas_core::{Canvas, Id, Model};
use canvas_rules::{EngineRegistry, RuleSet};
use serde_json::Value;

fn expected(file: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/woofx3").join(file);
    serde_json::from_str(&std::fs::read_to_string(path).expect("expected file")).expect("expected json")
}

fn run(canvas: &Canvas, model: &Model, only: Option<&[&str]>) -> Value {
    let manifest = canvas.manifest.as_ref().expect("manifest");
    let registry = EngineRegistry::with_defaults().expect("registry");
    let mut set = RuleSet::new(&canvas.rules, manifest.conventions(), &registry);
    if let Some(names) = only {
        let names: Vec<_> = names.iter().map(|n| name(n)).collect();
        set = set.select(&names).expect("selects");
    }
    serde_json::to_value(set.run(model).expect("runs")).expect("serializes")
}

/// The three edges `spikes/bend2/inject.py` adds to a copy of the model.
fn injected(model: &Model) -> Model {
    let mut model = model.clone();
    for (edge_id, from, to, kind) in [
        ("spike-inject-1", "scn-application", "db-store-system", "writes"),
        ("spike-inject-2", "mdl-fn-counter", "svc-nats", "publishes"),
        ("spike-inject-3", "svc-scenemanager", "svc-workflow", "depends"),
    ] {
        model = with_edge(model, edge(edge_id, kind, from, to));
    }
    model
}

#[test]
fn test_woofx3_fixture_loads_with_eight_rules() {
    let canvas = load_woofx3();
    assert_eq!(canvas.rules.len(), 8);
    assert!(canvas.model.nodes.len() > 100);
}

#[test]
fn test_woofx3_real_model_has_twelve_bus_findings() {
    let canvas = load_woofx3();
    let got = run(&canvas, &canvas.model, None);
    assert_eq!(got, expected("expected-real.json"));
    assert_eq!(got.as_array().expect("array").len(), 12);
}

#[test]
fn test_woofx3_injected_model_has_twenty_findings_with_all_rules() {
    let canvas = load_woofx3();
    let got = run(&canvas, &injected(&canvas.model), None);
    assert_eq!(got, expected("expected-injected.json"));
    assert_eq!(got.as_array().expect("array").len(), 20);
}

#[test]
fn test_woofx3_injected_model_has_fourteen_findings_with_the_invariant_rules() {
    let canvas = load_woofx3();
    let only = ["db-only", "modules-request", "bus-cloudevents"];
    let got = run(&canvas, &injected(&canvas.model), Some(&only));
    assert_eq!(got, expected("expected-injected-3.json"));
    assert_eq!(got.as_array().expect("array").len(), 14);
}

#[test]
fn test_woofx3_model_without_the_flagged_edges_is_clean() {
    let canvas = load_woofx3();
    let flagged_edges: BTreeSet<Id> = expected("expected-real.json")
        .as_array()
        .expect("array")
        .iter()
        .map(|v| v["element_refs"][0].as_str().and_then(|r| r.strip_prefix("edge:")).expect("edge ref"))
        .map(id)
        .collect();
    assert_eq!(flagged_edges.len(), 12);
    let mut clean = canvas.model.clone();
    clean.edges.retain(|edge_id, _| !flagged_edges.contains(edge_id));
    assert_eq!(run(&canvas, &clean, None), Value::Array(Vec::new()));
}
