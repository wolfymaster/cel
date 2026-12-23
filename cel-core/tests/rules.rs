//! Rule definitions: the file format, the `check` prop, and how `rules/` loads and writes back.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use cel_core::{
    Check, Clause, EngineId, Error, RuleDef, RuleName, RuleSeverity, RuleSpec, deserialize_cel, serialize_cel,
};

const DB_ONLY: &str = r#"{
  "engine": "predicate",
  "format": 1,
  "message": "edge into a database store starts outside svc-db",
  "name": "db-only",
  "severity": "must",
  "spec": {
    "kind": "edge-filter",
    "unless": [
      {
        "src_owner": "svc-db"
      }
    ],
    "when": [
      {
        "dst_area": "storage",
        "dst_kind": "store"
      }
    ]
  }
}
"#;

/// A table row's expectation about the error a bad input produces.
type ErrorTest = fn(&Error) -> bool;

fn golden(version: &str) -> BTreeMap<String, String> {
    fn walk(root: &Path, prefix: &str, files: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(root).expect("read golden dir") {
            let entry = entry.expect("entry");
            let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if entry.file_type().expect("type").is_dir() {
                walk(&entry.path(), &format!("{name}/"), files);
            } else {
                files.insert(name, fs::read_to_string(entry.path()).expect("read golden file"));
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(version), "", &mut files);
    files
}

fn rule_json(edit: impl Fn(&mut serde_json::Value)) -> String {
    let mut value: serde_json::Value = serde_json::from_str(DB_ONLY).expect("json");
    edit(&mut value);
    value.to_string()
}

#[test]
fn test_names_parse_table() {
    let cases: [(&str, bool); 9] = [
        ("db-only", true),
        ("a", true),
        ("rule-2", true),
        ("", false),
        ("Db-Only", false),
        ("-lead", false),
        ("trail-", false),
        ("double--dash", false),
        ("under_score", false),
    ];
    for (raw, valid) in cases {
        assert_eq!(raw.parse::<RuleName>().is_ok(), valid, "rule name {raw:?}");
        assert_eq!(raw.parse::<EngineId>().is_ok(), valid, "engine id {raw:?}");
    }
    assert!(RuleName::new("a".repeat(65)).is_err());
    assert!(RuleName::new("a".repeat(64)).is_ok());
}

#[test]
fn test_severity_parse_table() {
    assert_eq!("must".parse(), Ok(RuleSeverity::Must));
    assert_eq!("should".parse(), Ok(RuleSeverity::Should));
    assert_eq!("Must".parse::<RuleSeverity>(), Err(Error::UnknownRuleSeverity("Must".to_owned())));
    assert_eq!(RuleSeverity::Should.to_string(), "should");
}

#[test]
fn test_check_parse_table() {
    let name = |raw: &str| RuleName::new(raw).expect("name");
    let cases: [(&str, Result<Check, Error>); 6] = [
        ("manual", Ok(Check::Manual)),
        (" manual ", Ok(Check::Manual)),
        ("rule:db-only", Ok(Check::Rule(name("db-only")))),
        ("reviewed by hand each release", Ok(Check::Described("reviewed by hand each release".to_owned()))),
        ("rule:Not A Name", Err(Error::InvalidRuleName("Not A Name".to_owned()))),
        ("rule:", Err(Error::InvalidRuleName(String::new()))),
    ];
    for (raw, want) in cases {
        assert_eq!(raw.parse::<Check>(), want, "check {raw:?}");
    }
    assert_eq!(Check::Rule(name("db-only")).to_string(), "rule:db-only");
}

#[test]
fn test_rule_file_parses_and_writes_back_canonical() {
    let rule = RuleDef::from_json("db-only.json", DB_ONLY).expect("parses");
    assert_eq!(rule.name().as_str(), "db-only");
    assert_eq!(rule.engine().as_str(), "predicate");
    assert_eq!(rule.severity(), RuleSeverity::Must);
    let RuleSpec::EdgeFilter { when, unless } = rule.spec() else { panic!("edge filter") };
    assert_eq!(
        when,
        &[Clause { dst_kind: Some("store".into()), dst_area: Some("storage".into()), ..Clause::default() }]
    );
    assert_eq!(unless.len(), 1);
    assert_eq!(cel_core::canonical(&rule).expect("encodes"), DB_ONLY);
}

#[test]
fn test_rule_file_rejections_table() {
    let cases: Vec<(&str, String, ErrorTest)> = vec![
        ("format 2", rule_json(|v| v["format"] = 2.into()), |e| matches!(e, Error::UnsupportedRuleFormat(2))),
        ("reserved name", rule_json(|v| v["name"] = "rule-unknown-node".into()), |e| {
            matches!(e, Error::ReservedRuleName(_))
        }),
        ("reserved check name", rule_json(|v| v["name"] = "invariant-unknown-rule".into()), |e| {
            matches!(e, Error::ReservedRuleName(_))
        }),
        (
            "owner is not an id",
            rule_json(|v| v["spec"]["unless"] = serde_json::json!([{"src_owner": "not an id"}])),
            |e| matches!(e, Error::BadJson { .. }),
        ),
        ("bad name", rule_json(|v| v["name"] = "Db Only".into()), |e| matches!(e, Error::BadJson { .. })),
        ("bad engine", rule_json(|v| v["engine"] = "".into()), |e| matches!(e, Error::BadJson { .. })),
        ("bad severity", rule_json(|v| v["severity"] = "shall".into()), |e| matches!(e, Error::BadJson { .. })),
        ("codebase on a rule about the model", rule_json(|v| v["codebase"] = "backend".into()), |e| {
            matches!(e, Error::RuleCodebaseUnused(_))
        }),
        ("blank message", rule_json(|v| v["message"] = " ".into()), |e| matches!(e, Error::EmptyRuleMessage(_))),
        ("extra field", rule_json(|v| v["code"] = 1.into()), |e| matches!(e, Error::BadJson { .. })),
        ("unknown spec kind", rule_json(|v| v["spec"] = serde_json::json!({"kind": "nope"})), |e| {
            matches!(e, Error::BadJson { .. })
        }),
        ("unknown clause field", rule_json(|v| v["spec"]["when"] = serde_json::json!([{"src_kind": "a"}])), |e| {
            matches!(e, Error::BadJson { .. })
        }),
        ("empty clause", rule_json(|v| v["spec"]["unless"] = serde_json::json!([{}])), |e| {
            matches!(e, Error::EmptyRuleClause(_))
        }),
        ("no when", rule_json(|v| v["spec"]["when"] = serde_json::json!([])), |e| matches!(e, Error::EmptyRuleWhen(_))),
        (
            "extra spec field",
            rule_json(|v| v["spec"] = serde_json::json!({"kind": "single-writer", "extra": 1})),
            |e| matches!(e, Error::BadJson { .. }),
        ),
    ];
    for (label, text, expected) in cases {
        let err = RuleDef::from_json("r.json", &text).expect_err(label);
        assert!(expected(&err), "{label}: got {err:?}");
    }
}

#[test]
fn test_rule_file_unit_spec_kinds_parse() {
    for kind in ["service-has-area", "single-writer", "max-children", "containment-acyclic", "service-depends-acyclic"]
    {
        let text = rule_json(|v| v["spec"] = serde_json::json!({ "kind": kind }));
        let rule = RuleDef::from_json("r.json", &text).expect(kind);
        assert!(cel_core::canonical(&rule).expect("encodes").contains(kind));
    }
}

#[test]
fn test_rules_dir_loads_and_writes_back_byte_identical() {
    let mut files = golden("v1");
    files.insert(".cel/rules/db-only.json".to_owned(), DB_ONLY.to_owned());
    let loaded = deserialize_cel(&files).expect("loads");
    assert_eq!(loaded.cel.rules.keys().map(RuleName::as_str).collect::<Vec<_>>(), ["db-only"]);
    assert_eq!(serialize_cel(&loaded.cel).expect("serializes"), files);
}

#[test]
fn test_legacy_models_without_rules_dir_still_load() {
    for version in ["v0", "v1"] {
        let loaded = deserialize_cel(&golden(version)).expect("loads");
        assert!(loaded.cel.rules.is_empty(), "{version}");
    }
}

#[test]
fn test_rules_dir_rejects_a_reserved_rule_name() {
    let mut files = golden("v1");
    let text = DB_ONLY.replace("db-only", "rule-unknown-node");
    files.insert(".cel/rules/rule-unknown-node.json".to_owned(), text);
    assert!(matches!(deserialize_cel(&files), Err(Error::ReservedRuleName(_))));
}

#[test]
fn test_rules_dir_rejects_stray_and_mismatched_files() {
    let cases: [(&str, &str, ErrorTest); 4] = [
        (".cel/rules/db-only.txt", DB_ONLY, |e| matches!(e, Error::UnexpectedPath(_))),
        (".cel/rules/Db_Only.json", DB_ONLY, |e| matches!(e, Error::UnexpectedPath(_))),
        (".cel/rules/other-name.json", DB_ONLY, |e| matches!(e, Error::RuleNameMismatch { .. })),
        (".cel/rules/db-only.json", "{", |e| matches!(e, Error::BadJson { .. })),
    ];
    for (path, text, expected) in cases {
        let mut files = golden("v1");
        files.insert(path.to_owned(), text.to_owned());
        let err = deserialize_cel(&files).expect_err(path);
        assert!(expected(&err), "{path}: got {err:?}");
    }
}
