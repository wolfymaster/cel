//! Golden directories under `tests/golden`: what is on disk loads, and writes back unchanged.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use canvas_core::{
    Canvas, Error, GUIDE_PATH, MANIFEST_PATH, Model, Node, Op, Warning, apply_op, check, deserialize,
    deserialize_canvas, format_schemas, serialize, serialize_canvas,
};
use serde_json::Value;

fn read_dir(root: &Path, prefix: &str, files: &mut BTreeMap<String, String>) {
    let mut entries: Vec<_> = fs::read_dir(root).expect("read golden dir").map(|e| e.expect("entry")).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
        if entry.file_type().expect("type").is_dir() {
            read_dir(&entry.path(), &format!("{name}/"), files);
        } else {
            files.insert(name, fs::read_to_string(entry.path()).expect("read golden file"));
        }
    }
}

fn golden(version: &str) -> BTreeMap<String, String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(version);
    let mut files = BTreeMap::new();
    read_dir(&root, "", &mut files);
    files
}

#[test]
fn test_golden_v1_loads_and_rewrites_byte_identical() {
    let files = golden("v1");
    let loaded = deserialize_canvas(&files).expect("v1 loads");
    assert_eq!(loaded.warnings, Vec::new());
    assert_eq!(serialize_canvas(&loaded.canvas).expect("serializes"), files);
}

#[test]
fn test_golden_v0_loads_with_legacy_warning_and_rewrites_byte_identical() {
    let files = golden("v0");
    assert!(!files.contains_key(MANIFEST_PATH));
    let loaded = deserialize_canvas(&files).expect("v0 loads");
    assert_eq!(loaded.warnings, [Warning::LegacyV0]);
    assert_eq!(loaded.canvas.manifest, None);
    assert_eq!(serialize_canvas(&loaded.canvas).expect("serializes"), files);
}

#[test]
fn test_deserialize_returns_only_the_model_for_both_versions() {
    for version in ["v0", "v1"] {
        let files = golden(version);
        let model = deserialize(&files).expect("loads");
        assert_eq!(model, deserialize_canvas(&files).expect("loads").canvas.model, "{version}");
        let model_files: BTreeMap<_, _> = files
            .iter()
            .filter(|(p, _)| *p != MANIFEST_PATH && *p != GUIDE_PATH)
            .map(|(p, t)| (p.clone(), t.clone()))
            .collect();
        assert_eq!(serialize(&model).expect("serializes"), model_files, "{version}");
    }
}

#[test]
fn test_deserialize_rejects_stray_and_invalid_files() {
    let mut stray = golden("v1");
    stray.insert(".canvas/notes.txt".to_owned(), String::new());
    assert!(matches!(deserialize(&stray), Err(Error::UnexpectedPath(p)) if p == ".canvas/notes.txt"));

    let mut bad = golden("v1");
    bad.insert(MANIFEST_PATH.to_owned(), r#"{"format_version": 2, "project": {"name": "x"}}"#.to_owned());
    assert!(matches!(deserialize(&bad), Err(Error::UnsupportedFormatVersion(2))));
}

#[test]
fn test_golden_v1_notes_and_props_survive_the_round_trip() {
    let loaded = deserialize_canvas(&golden("v1")).expect("v1 loads");
    let inv: &Node = loaded.canvas.model.nodes.values().find(|n| n.kind.as_str() == "invariant").expect("invariant");
    assert!(inv.notes.starts_with("Two writers raced"));
    assert_eq!(inv.props.get("severity").map(String::as_str), Some("must"));
    assert_eq!(inv.props.get("source").map(String::as_str), Some("docs/rules.md#single-writer"));
}

#[test]
fn test_golden_v1_passes_its_own_checks() {
    let loaded = deserialize_canvas(&golden("v1")).expect("v1 loads");
    let manifest = loaded.canvas.manifest.expect("manifest");
    assert_eq!(check(&manifest, &loaded.canvas.model), Vec::new());
}

#[test]
fn test_serialize_canvas_without_notes_or_props_omits_both_keys() {
    let files = serialize(&deserialize(&golden("v0")).expect("loads")).expect("serializes");
    assert!(files.values().all(|text| !text.contains("\"notes\"") && !text.contains("\"props\"")));
}

#[test]
fn test_canvas_without_manifest_or_guide_writes_only_the_model() {
    let canvas = Canvas { manifest: None, guide: None, model: Model::new(), rules: BTreeMap::new() };
    assert_eq!(serialize_canvas(&canvas).expect("serializes"), BTreeMap::new());
}

#[test]
fn test_format_schemas_have_expected_keys_and_required_fields() {
    let schemas = format_schemas();
    assert_eq!(schemas.keys().copied().collect::<Vec<_>>(), ["edge", "machine", "manifest", "node", "ops", "rule"]);
    let required = |name: &str| -> Vec<String> {
        schemas[name]["required"]
            .as_array()
            .expect("required array")
            .iter()
            .map(|v| v.as_str().expect("string").to_owned())
            .collect()
    };
    for field in ["id", "kind", "name", "tags", "contract", "code_refs"] {
        assert!(required("node").contains(&field.to_owned()), "node requires {field}");
    }
    for field in ["notes", "props"] {
        assert!(!required("node").contains(&field.to_owned()), "node does not require {field}");
        assert!(schemas["node"]["properties"].get(field).is_some(), "node describes {field}");
    }
    assert_eq!(required("edge"), ["id", "from", "to", "kind", "label"]);
    assert_eq!(required("manifest"), ["format_version", "project"]);
    assert_eq!(required("machine"), ["root"]);
    assert_eq!(required("rule"), ["format", "name", "engine", "severity", "message", "spec"]);
    assert_eq!(schemas["ops"]["type"], "array");
    assert_eq!(schemas["node"]["$defs"]["Id"]["pattern"], Value::from("^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$"));
}

#[test]
fn test_format_schemas_describe_the_golden_files() {
    let files = golden("v1");
    let schemas = format_schemas();
    let node: Value = serde_json::from_str(&files[".canvas/nodes/inv-single-writer.json"]).expect("json");
    let node_props = schemas["node"]["properties"].as_object().expect("properties");
    for key in node.as_object().expect("object").keys() {
        assert!(node_props.contains_key(key), "node schema lacks {key}");
    }
    let manifest: Value = serde_json::from_str(&files[MANIFEST_PATH]).expect("json");
    let manifest_props = schemas["manifest"]["properties"].as_object().expect("properties");
    for key in manifest.as_object().expect("object").keys() {
        assert!(manifest_props.contains_key(key), "manifest schema lacks {key}");
    }
    assert_eq!(schemas["manifest"]["$defs"]["FormatVersion"]["const"], 1);
}

#[test]
fn test_ops_json_carries_notes_and_props_patches() {
    let op: Op =
        serde_json::from_str(r#"{"op": "update_node", "id": "api", "patch": {"notes": "why", "props": {"k": "v"}}}"#)
            .expect("op parses");
    let before = deserialize(&golden("v1")).expect("loads");
    let after = apply_op(&before, &op).expect("applies");
    let api = &after.nodes[&"api".parse().expect("id")];
    assert_eq!(api.notes, "why");
    assert_eq!(api.props.get("k").map(String::as_str), Some("v"));
}
