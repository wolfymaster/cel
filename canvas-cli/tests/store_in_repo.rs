//! The in-repo store must behave exactly as the CLI always did: a write touches only the files
//! whose canonical text changed, and every other file keeps its bytes and its modification time.

mod common;

use std::fs;
use std::time::{Duration, SystemTime};

use canvas_cli::Repo;
use canvas_core::{Id, deserialize_canvas};
use common::Fixture;

const LONG_AGO: Duration = Duration::from_secs(1_000_000_000);

fn node_json(id: &str) -> String {
    // Deliberately not the canonical layout: the CLI must not "tidy" files it has no reason to write.
    format!(r#"{{"id":"{id}","kind":"module","name":"{id}","parent_id":null,"tags":[],"contract":"","code_refs":[]}}"#)
}

struct Snapshot {
    path: std::path::PathBuf,
    bytes: Vec<u8>,
    modified: SystemTime,
}

fn age_and_snapshot(fixture: &Fixture, relative: &str) -> Snapshot {
    let path = fixture.path().join(relative);
    let past = SystemTime::UNIX_EPOCH + LONG_AGO;
    fs::File::options().write(true).open(&path).expect("open").set_modified(past).expect("set mtime");
    Snapshot {
        bytes: fs::read(&path).expect("read"),
        modified: fs::metadata(&path).expect("meta").modified().expect("mtime"),
        path,
    }
}

fn assert_untouched(snapshot: &Snapshot) {
    assert_eq!(fs::read(&snapshot.path).expect("read"), snapshot.bytes, "{}", snapshot.path.display());
    let modified = fs::metadata(&snapshot.path).expect("meta").modified().expect("mtime");
    assert_eq!(modified, snapshot.modified, "{} was rewritten", snapshot.path.display());
}

fn fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write("src/a.ts", "export const a = 1;\n");
    fixture.commit("code");
    fixture.init_canvas();
    for id in ["keep", "change", "drop"] {
        fixture.write(&format!(".canvas/nodes/{id}.json"), &node_json(id));
    }
    fixture
}

#[test]
fn test_sync_style_write_changes_only_the_edited_node_file() {
    let fixture = fixture();
    let untouched: Vec<Snapshot> = ["canvas.json", "guide.md", "nodes/keep.json", "nodes/drop.json"]
        .iter()
        .map(|f| age_and_snapshot(&fixture, &format!(".canvas/{f}")))
        .collect();
    let repo = Repo::open(fixture.path(), canvas_app::Services::system().unwrap()).expect("open");
    let base = repo.working_model().expect("read").expect("a model");
    let old = deserialize_canvas(&base.files).expect("load").canvas.model;
    let mut new = old.clone();
    new.nodes.get_mut(&Id::new("change").expect("id")).expect("node").name = "renamed".to_owned();

    let touched = repo.write_canvas(&base, &old, &new).expect("write").touched;

    assert_eq!(touched, [".canvas/nodes/change.json"]);
    untouched.iter().for_each(assert_untouched);
    let rewritten = fs::read_to_string(fixture.path().join(".canvas/nodes/change.json")).expect("read");
    assert!(rewritten.contains("\"name\": \"renamed\""), "{rewritten}");
}

#[test]
fn test_curate_style_write_adds_and_removes_files_and_keeps_the_rest() {
    let fixture = fixture();
    let untouched: Vec<Snapshot> = ["canvas.json", "guide.md", "nodes/keep.json", "nodes/change.json"]
        .iter()
        .map(|f| age_and_snapshot(&fixture, &format!(".canvas/{f}")))
        .collect();
    let repo = Repo::open(fixture.path(), canvas_app::Services::system().unwrap()).expect("open");
    let base = repo.working_model().expect("read").expect("a model");
    let old = deserialize_canvas(&base.files).expect("load").canvas.model;
    let mut new = old.clone();
    let mut added = new.nodes.get(&Id::new("keep").expect("id")).expect("node").clone();
    added.id = Id::new("added").expect("id");
    added.name = "added".to_owned();
    new.nodes.insert(added.id.clone(), added);
    new.nodes.remove(&Id::new("drop").expect("id"));

    let touched = repo.write_canvas(&base, &old, &new).expect("write").touched;

    assert_eq!(touched, [".canvas/nodes/added.json", ".canvas/nodes/drop.json"]);
    untouched.iter().for_each(assert_untouched);
    assert!(fixture.path().join(".canvas/nodes/added.json").is_file());
    assert!(!fixture.path().join(".canvas/nodes/drop.json").exists());
}

#[test]
fn test_write_canvas_refuses_a_base_that_changed_since_it_was_read() {
    let fixture = fixture();
    let repo = Repo::open(fixture.path(), canvas_app::Services::system().unwrap()).expect("open");
    let base = repo.working_model().expect("read").expect("a model");
    let old = deserialize_canvas(&base.files).expect("load").canvas.model;
    let mut new = old.clone();
    new.nodes.get_mut(&Id::new("change").expect("id")).expect("node").name = "renamed".to_owned();

    let other = fixture.path().join(".canvas/nodes/keep.json");
    let edited =
        fs::read_to_string(&other).expect("read").replace("\"name\"", "\"name\": \"edited elsewhere\", \"was\"");
    fs::write(&other, edited).expect("edit behind the repo's back");

    let result = repo.write_canvas(&base, &old, &new);
    assert!(matches!(result, Err(canvas_cli::Error::App(canvas_app::Error::StaleModel { .. }))), "{result:?}");
    let change = fs::read_to_string(fixture.path().join(".canvas/nodes/change.json")).expect("read");
    assert!(!change.contains("renamed"), "nothing was written: {change}");
}

#[test]
fn test_writing_an_unchanged_model_touches_nothing() {
    let fixture = fixture();
    let all: Vec<Snapshot> = ["canvas.json", "guide.md", "nodes/keep.json"]
        .iter()
        .map(|f| age_and_snapshot(&fixture, &format!(".canvas/{f}")))
        .collect();
    let repo = Repo::open(fixture.path(), canvas_app::Services::system().unwrap()).expect("open");
    let base = repo.working_model().expect("read").expect("a model");
    let model = deserialize_canvas(&base.files).expect("load").canvas.model;
    assert!(repo.write_canvas(&base, &model, &model).expect("write").touched.is_empty());
    all.iter().for_each(assert_untouched);
}
