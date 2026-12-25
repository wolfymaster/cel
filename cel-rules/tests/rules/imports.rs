//! The import engine over the files of `tests/fixtures/imports`.

use std::path::{Path, PathBuf};

use cel_core::{CodeRef, CodeScope, Conventions, EngineId, RuleSeverity};
use cel_rules::{EngineRegistry, Error, RuleSet, Violation};
use serde_json::{Value, json};

use crate::common::{id, model, node, rule, rules_of};

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/imports")
}

fn rule_json(name: &str, engine: &str, severity: &str, spec: Value) -> String {
    json!({
        "format": 1, "name": name, "engine": engine, "severity": severity,
        "message": format!("{name} broken"), "spec": spec
    })
    .to_string()
}

fn run_with(registry: &EngineRegistry, model: &cel_core::Model, text: &str) -> Result<Vec<Violation>, Error> {
    let rules = rules_of(vec![rule(text)]);
    let conventions = Conventions::default();
    RuleSet::new(&rules, &conventions, registry).run(model)
}

fn run(spec: Value) -> Vec<Violation> {
    let registry =
        EngineRegistry::with_source_root(fixture_root(), vec![CodeScope::whole_project()]).expect("registry");
    run_with(&registry, &model(Vec::new(), Vec::new()), &rule_json("probe", "imports", "must", spec)).expect("runs")
}

fn messages(violations: &[Violation]) -> Vec<&str> {
    violations.iter().map(|v| v.message.as_str()).collect()
}

#[test]
fn test_imports_engine_flags_table() {
    let cases: [(&str, Value, &[&str]); 6] = [
        (
            "specifier glob crosses `/` and stays inside the path glob",
            json!({"kind": "forbid-imports", "paths": ["src/domain/**"], "specifiers": ["@nestjs/*"]}),
            &[
                "probe broken: src/domain/pure.ts:1 imports \"@nestjs/common\"",
                "probe broken: src/domain/pure.ts:2 imports \"@nestjs/core/testing\"",
            ],
        ),
        (
            "re-exports count as imports",
            json!({"kind": "forbid-imports", "paths": ["src/domain/**"], "specifiers": ["lodash"]}),
            &["probe broken: src/domain/pure.ts:4 imports \"lodash\""],
        ),
        (
            "a file with syntax errors is read best effort",
            json!({"kind": "forbid-imports", "paths": ["src/broken/**"], "specifiers": ["@nestjs/*"]}),
            &["probe broken: src/broken/syntax-error.ts:1 imports \"@nestjs/common\""],
        ),
        (
            "auth stops at the edge: static imports only, other targets allowed",
            json!({"kind": "forbid-cross-imports", "from": ["src/auth/**"], "into": ["src/edge/**"]}),
            &["probe broken: src/auth/login.ts imports src/edge/gate.ts"],
        ),
        (
            "string literals outside the allowed file, jsx and syntax-error files included",
            json!({"kind": "forbid-string-literals", "patterns": ["stream:*"], "allowed_in": ["src/perms.ts"]}),
            &[
                "probe broken: src/broken/syntax-error.ts:3 has the string literal \"stream:read\"",
                "probe broken: src/handlers/stream.tsx:1 has the string literal \"stream:read\"",
                "probe broken: src/handlers/stream.tsx:3 has the string literal \"stream:write\"",
            ],
        ),
        (
            "nothing matches",
            json!({"kind": "forbid-string-literals", "patterns": ["nothing:*"], "allowed_in": ["src/perms.ts"]}),
            &[],
        ),
    ];
    for (case, spec, expected) in cases {
        assert_eq!(messages(&run(spec)), expected, "{case}");
    }
}

#[test]
fn test_imports_engine_severity_comes_from_the_rule() {
    let registry =
        EngineRegistry::with_source_root(fixture_root(), vec![CodeScope::whole_project()]).expect("registry");
    let spec = json!({"kind": "forbid-cross-imports", "from": ["src/auth/**"], "into": ["src/edge/**"]});
    let got = run_with(&registry, &model(Vec::new(), Vec::new()), &rule_json("probe", "imports", "should", spec))
        .expect("runs");
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].severity, RuleSeverity::Should);
    assert_eq!(got[0].invariant_id, None);
}

#[test]
fn test_imports_engine_flags_the_node_that_owns_the_file() {
    let mut owner = node("auth-login", "module", None, None);
    owner.code_refs.push(CodeRef { codebase: None, path: "src/auth/login.ts".to_owned(), symbol: "login".to_owned() });
    let registry =
        EngineRegistry::with_source_root(fixture_root(), vec![CodeScope::whole_project()]).expect("registry");
    let spec = json!({"kind": "forbid-cross-imports", "from": ["src/auth/**"], "into": ["src/edge/**"]});
    let got = run_with(&registry, &model(vec![owner], Vec::new()), &rule_json("probe", "imports", "must", spec))
        .expect("runs");
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].element_refs, vec![cel_core::Ref::Node(id("auth-login"))]);
}

#[test]
fn test_imports_engine_without_a_source_tree_reports_nothing() {
    let registry = EngineRegistry::with_defaults().expect("registry");
    let spec = json!({"kind": "forbid-imports", "paths": ["**"], "specifiers": ["*"]});
    let got = run_with(&registry, &model(Vec::new(), Vec::new()), &rule_json("probe", "imports", "must", spec));
    assert_eq!(got, Ok(Vec::new()));
}

#[test]
fn test_imports_engine_failures_are_loud() {
    let registry =
        EngineRegistry::with_source_root(fixture_root(), vec![CodeScope::whole_project()]).expect("registry");
    let empty = model(Vec::new(), Vec::new());
    let unsupported = rule_json("probe", "imports", "must", json!({"kind": "service-has-area"}));
    assert!(matches!(run_with(&registry, &empty, &unsupported), Err(Error::UnsupportedSpec { .. })));
    let wrong_engine = rule_json(
        "probe",
        "predicate",
        "must",
        json!({"kind": "forbid-imports", "paths": ["**"], "specifiers": ["*"]}),
    );
    assert!(matches!(run_with(&registry, &empty, &wrong_engine), Err(Error::UnsupportedSpec { .. })));
    let bad_glob =
        rule_json("probe", "imports", "must", json!({"kind": "forbid-imports", "paths": ["["], "specifiers": ["*"]}));
    assert!(matches!(run_with(&registry, &empty, &bad_glob), Err(Error::BadGlob { .. })));
    let unknown = rule_json("probe", "no-such-engine", "must", json!({"kind": "service-has-area"}));
    let expected = EngineId::new("no-such-engine").expect("engine id");
    assert_eq!(run_with(&registry, &empty, &unknown), Err(Error::UnknownEngine(expected)));
}

#[test]
fn test_imports_engine_missing_source_root_is_an_error() {
    let registry = EngineRegistry::with_source_root(fixture_root().join("nope"), vec![CodeScope::whole_project()])
        .expect("registry");
    let spec = json!({"kind": "forbid-imports", "paths": ["**"], "specifiers": ["*"]});
    let got = run_with(&registry, &model(Vec::new(), Vec::new()), &rule_json("probe", "imports", "must", spec));
    assert!(matches!(got, Err(Error::SourceRead { .. })));
}
