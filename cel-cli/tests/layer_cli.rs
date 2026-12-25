//! `cel layer` against a real repository: the in-repo store for the commands themselves, and the
//! object store (the in-process S3 server) for sharing a layer between machines and expiring it.

mod common;
#[allow(dead_code, reason = "each test binary uses a different subset of the test server")]
#[path = "../../cel-app/tests/common/s3_server.rs"]
mod s3_server;

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use cel_app::{GitLayerStore, LayerStore};
use cel_cli::cli::parse_age;
use common::{Fixture, Run, cel_in, cel_with_env, run_in, ts_repo};
use s3_server::S3Server;
use serde_json::{Value, json};

const MUST_RULE: &str = "no-direct-calls";
const BUCKET: &str = "cel-models";
const ORIGIN: &str = "https://github.com/acme/widgets.git";
const CREDENTIALS: [(&str, &str); 2] =
    [("AWS_ACCESS_KEY_ID", "AKIALAYERTESTKEY"), ("AWS_SECRET_ACCESS_KEY", "layer-test-secret")];

fn rule_file() -> String {
    let rule = json!({
        "format": 1, "name": MUST_RULE, "engine": "predicate", "severity": "must",
        "message": "no direct calls", "spec": {"kind": "edge-filter", "when": [{"edge_kind": "calls", "cross_service": true}]}
    });
    format!("{}\n", serde_json::to_string_pretty(&rule).expect("json"))
}

/// Two services with three modules each and a rule against calls between them, committed.
fn services() -> Fixture {
    let repo = Fixture::new();
    repo.write("a.txt", "x");
    repo.commit("code");
    repo.init_cel();
    repo.node("s1", "service", None, &[]).node("s2", "service", None, &[]);
    for (service, prefix) in [("s1", "m"), ("s2", "n")] {
        for i in 1..=3 {
            repo.node(&format!("{prefix}{i}"), "module", Some(service), &[]);
        }
    }
    repo.write(&format!(".cel/rules/{MUST_RULE}.json"), &rule_file());
    repo.commit("model");
    repo
}

fn ops_file(dir: &Path, ops: &Value) -> String {
    let path = dir.join("ops.json");
    fs::write(&path, ops.to_string()).expect("write ops");
    path.display().to_string()
}

fn calls_op() -> Value {
    json!([{"op": "add_edge", "edge": {"id": "e1", "from": "m1", "to": "n1", "kind": "calls", "label": ""}}])
}

fn ok(repo: &Fixture, args: &[&str]) -> Run {
    let run = repo.cel(args);
    assert_eq!(run.code, 0, "{args:?}: {}{}", run.stdout, run.stderr);
    run
}

#[test]
fn test_parse_age_reads_a_number_and_a_unit() {
    let table: [(&str, Option<u64>); 12] = [
        ("90s", Some(90)),
        ("30m", Some(1800)),
        ("12h", Some(43_200)),
        ("14d", Some(1_209_600)),
        ("2w", Some(1_209_600)),
        ("0s", Some(0)),
        ("", None),
        ("d", None),
        ("14", None),
        ("-1d", None),
        ("1.5d", None),
        ("18446744073709551615w", None),
    ];
    for (raw, seconds) in table {
        assert_eq!(parse_age(raw).ok(), seconds.map(Duration::from_secs), "{raw:?}");
    }
}

#[test]
fn test_layer_upsert_creates_then_leaves_the_same_input_unchanged() {
    let repo = services();
    let ops = ops_file(repo.path(), &calls_op());

    let created = ok(&repo, &["layer", "upsert", "pr-1", "--ops", &ops, "--format", "json"]).json();
    assert_eq!(created, json!({"layer": "pr-1", "action": "created", "state": "drafting", "described": false}));
    let again = ok(&repo, &["layer", "upsert", "pr-1", "--ops", &ops, "--format", "json"]).json();
    assert_eq!(again["action"], "unchanged");
    let text = ok(&repo, &["layer", "upsert", "pr-1", "--ops", &ops]);
    assert_eq!(text.stdout, "layer pr-1 unchanged (drafting)\n");
}

#[test]
fn test_layer_check_fails_on_the_violation_the_layer_introduces() {
    let repo = services();
    let ops = ops_file(repo.path(), &calls_op());
    ok(&repo, &["layer", "upsert", "pr-1", "--ops", &ops]);

    let run = repo.cel(&["layer", "check", "pr-1", "--format", "json"]);

    assert_eq!(run.code, 1, "{}{}", run.stdout, run.stderr);
    let report = run.json();
    assert_eq!(report["layers"], json!(["pr-1"]));
    assert_eq!(report["new_violations"][0]["rule"], MUST_RULE);

    let empty = ok(&repo, &["layer", "upsert", "pr-2"]);
    assert!(empty.stdout.contains("created"), "{}", empty.stdout);
    let clean = repo.cel(&["layer", "check", "pr-2", "--rules"]);
    assert_eq!(clean.code, 0, "{}{}", clean.stdout, clean.stderr);
}

#[test]
fn test_layer_check_an_unknown_layer_could_not_run() {
    let repo = services();
    let run = repo.cel(&["layer", "check", "nope", "--format", "json"]);
    assert_eq!(run.code, 2, "{}{}", run.stdout, run.stderr);
}

#[test]
fn test_layer_upsert_reads_the_description_from_a_file_and_from_standard_input() {
    let repo = services();
    let file = repo.path().join("body.md");
    fs::write(&file, "Title\n\nBody from a file.\n").expect("write");
    let run =
        ok(&repo, &["layer", "upsert", "pr-1", "--description-file", file.to_str().expect("utf8"), "--format", "json"]);
    assert_eq!(run.json()["described"], true);

    let mut child = Command::new(env!("CARGO_BIN_EXE_cel"))
        .arg("--repo")
        .arg(repo.path())
        .args(["layer", "upsert", "pr-1", "--description", "-", "--format", "json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    child.stdin.take().expect("stdin").write_all(b"Piped title\n\nBody from stdin.\n").expect("write stdin");
    let piped = child.wait_with_output().expect("wait");
    assert_eq!(piped.status.code(), Some(0), "{}", String::from_utf8_lossy(&piped.stderr));

    let layers =
        GitLayerStore::new(cel_app::GitRepo::new(repo.path(), &Default::default(), &Default::default()).expect("repo"));
    let record = layers.get("pr-1").expect("get").expect("record");
    assert_eq!(record.narration.description.expect("description").text, "Piped title\n\nBody from stdin.\n");
}

#[test]
fn test_layer_upsert_with_a_blank_description_is_a_usage_error() {
    let repo = services();
    let run = repo.cel(&["layer", "upsert", "pr-1", "--description", "  "]);
    assert_eq!(run.code, 2, "{}{}", run.stdout, run.stderr);
    assert!(run.stderr.contains("empty"), "{}", run.stderr);
}

#[test]
fn test_layer_upsert_from_a_directory_takes_its_model() {
    let repo = services();
    let other = services();
    other.node("extra", "service", None, &[]);

    let run =
        ok(&repo, &["layer", "upsert", "pr-1", "--from", other.path().to_str().expect("utf8"), "--format", "json"]);
    assert_eq!(run.json()["action"], "created");
    let diff = ok(&repo, &["diff", "--layer", "pr-1", "--format", "json"]).json();
    assert_eq!(diff["added"], json!(["node:extra"]), "{diff}");
}

#[test]
fn test_layer_upsert_updates_when_the_input_changes() {
    let repo = services();
    let ops = ops_file(repo.path(), &calls_op());
    ok(&repo, &["layer", "upsert", "pr-1", "--ops", &ops]);
    let none = ops_file(repo.path(), &json!([]));

    let run = ok(&repo, &["layer", "upsert", "pr-1", "--ops", &none, "--format", "json"]);

    assert_eq!(run.json()["action"], "updated");
    assert_eq!(repo.cel(&["layer", "check", "pr-1"]).code, 0);
}

#[test]
fn test_layer_upsert_with_ops_the_model_rejects_could_not_run() {
    let repo = services();
    let bad = ops_file(repo.path(), &json!([{"op": "remove_node", "id": "ghost"}]));
    let run = repo.cel(&["layer", "upsert", "pr-1", "--ops", &bad]);
    assert_eq!(run.code, 2, "{}{}", run.stdout, run.stderr);
    assert_eq!(repo.cel(&["layer", "check", "pr-1"]).code, 2, "nothing was created");
}

#[test]
fn test_layer_abandon_is_idempotent_and_an_abandoned_layer_refuses_new_content() {
    let repo = services();
    let ops = ops_file(repo.path(), &calls_op());
    ok(&repo, &["layer", "upsert", "pr-1", "--ops", &ops]);

    let first = ok(&repo, &["layer", "abandon", "pr-1", "--format", "json"]).json();
    assert_eq!(first, json!({"layer": "pr-1", "action": "abandoned", "state": "abandoned", "described": false}));
    assert_eq!(ok(&repo, &["layer", "abandon", "pr-1", "--format", "json"]).json()["action"], "already_abandoned");

    let none = ops_file(repo.path(), &json!([]));
    let refused = repo.cel(&["layer", "upsert", "pr-1", "--ops", &none]);
    assert_eq!(refused.code, 1, "{}{}", refused.stdout, refused.stderr);
    assert!(refused.stderr.contains("abandoned"), "{}", refused.stderr);
}

#[test]
fn test_layer_abandon_an_unknown_layer_could_not_run() {
    let repo = services();
    assert_eq!(repo.cel(&["layer", "abandon", "nope"]).code, 2);
}

#[test]
fn test_layer_delete_removes_the_record_and_repeating_it_is_not_an_error() {
    let repo = services();
    ok(&repo, &["layer", "upsert", "pr-1"]);

    let first = ok(&repo, &["layer", "delete", "pr-1", "--format", "json"]).json();
    assert_eq!(first, json!({"layer": "pr-1", "action": "deleted", "state": null, "described": false}));
    assert_eq!(ok(&repo, &["layer", "delete", "pr-1", "--format", "json"]).json()["action"], "absent");
    assert_eq!(repo.cel(&["layer", "check", "pr-1"]).code, 2);
}

#[test]
fn test_layer_gc_needs_a_store_that_can_expire_records() {
    let repo = services();
    let run = repo.cel(&["layer", "gc"]);
    assert_eq!(run.code, 2, "{}{}", run.stdout, run.stderr);
}

#[test]
fn test_layer_gc_rejects_a_malformed_duration() {
    let repo = services();
    let run = run_in(repo.path(), &["layer", "gc", "--older-than", "soon"]);
    assert_eq!(run.code, 2, "{}{}", run.stdout, run.stderr);
}

/// A project that keeps its model in a bucket, and the way to run `cel` against it from any clone.
struct Bucketed {
    author: Fixture,
    home: tempfile::TempDir,
    server: S3Server,
}

impl Bucketed {
    fn new() -> Self {
        let server = S3Server::start(BUCKET).expect("s3 server");
        let author = ts_repo();
        author.git(&["remote", "add", "origin", ORIGIN]);
        let world = Self { author, home: tempfile::tempdir().expect("temp dir"), server };
        let spec = format!(
            "object-store:s3://{BUCKET}/models?endpoint={}&path_style=true&allow_http=true",
            world.server.endpoint()
        );
        world.ok(world.author.path(), &["backend", "set", "--committed", &spec]);
        world.ok(world.author.path(), &["init"]);
        world.ok(world.author.path(), &["push"]);
        world.author.commit("choose the object-store");
        world
    }

    fn run(&self, project: &Path, args: &[&str]) -> Run {
        let mut full = vec!["--project", project.to_str().expect("utf8"), "--branch", "main"];
        full.extend_from_slice(args);
        cel_with_env(project, self.home.path(), &CREDENTIALS, &full)
    }

    fn ok(&self, project: &Path, args: &[&str]) -> Run {
        let run = self.run(project, args);
        assert_eq!(run.code, 0, "{args:?}: {}{}", run.stdout, run.stderr);
        run
    }

    /// A fresh checkout, as a CI runner has: no model, no cache, nothing fetched.
    fn ci_clone(&self) -> (tempfile::TempDir, std::path::PathBuf) {
        let parent = tempfile::tempdir().expect("temp dir");
        let clone = parent.path().join("ci");
        Fixture::git_at(
            parent.path(),
            &["clone", "-q", self.author.path().to_str().expect("utf8"), clone.to_str().expect("utf8")],
        );
        Fixture::git_at(&clone, &["remote", "set-url", "origin", ORIGIN]);
        Fixture::git_at(&clone, &["checkout", "-q", "--detach"]);
        (parent, clone)
    }

    fn keys(&self, needle: &str) -> usize {
        self.server.keys().iter().filter(|key| key.contains(needle)).count()
    }
}

#[test]
fn test_layer_in_a_bucket_is_shared_with_a_fresh_clone_and_expired_by_gc() {
    let world = Bucketed::new();
    let (_a, one) = world.ci_clone();
    let (_b, two) = world.ci_clone();
    world.ok(&one, &["pull"]);
    world.ok(&two, &["pull"]);
    let description = one.join("pr.md");
    fs::write(&description, "Add a service\n").expect("write");

    let up = world.ok(
        &one,
        &["layer", "upsert", "pr-7", "--description-file", description.to_str().expect("utf8"), "--format", "json"],
    );
    assert_eq!(up.json()["action"], "created");
    assert_eq!(world.keys("records/drafts/pr-7/"), 1, "the layer reached the bucket");

    let seen = world.ok(&two, &["layer", "check", "pr-7", "--format", "json"]);
    assert_eq!(seen.json()["layers"], json!(["pr-7"]), "another clone sees the layer");

    let dry = world.ok(&two, &["layer", "gc", "--older-than", "0s", "--dry-run", "--format", "json"]);
    assert_eq!(dry.json()["removed"], json!([]), "a layer that is not abandoned is not expired");
    world.ok(&two, &["layer", "abandon", "pr-7"]);
    let young = world.ok(&one, &["layer", "gc", "--format", "json"]);
    assert_eq!(young.json()["removed"], json!([]), "the default age keeps a layer abandoned just now");
    let dry = world.ok(&one, &["layer", "gc", "--older-than", "0s", "--dry-run", "--format", "json"]);
    assert_eq!(dry.json()["dry_run"], true);
    assert_eq!(dry.json()["removed"][0]["name"], "pr-7");
    assert_eq!(world.keys("records/drafts/pr-7/"), 2, "a dry run deletes nothing");

    let gc = world.ok(&one, &["layer", "gc", "--older-than", "0s", "--format", "json"]);
    assert_eq!(gc.json()["removed"][0]["name"], "pr-7");
    assert_eq!(world.keys("records/drafts/pr-7/"), 0);
    let again = world.ok(&one, &["layer", "gc", "--older-than", "0s", "--format", "json"]);
    assert_eq!(again.json()["removed"], json!([]));
}

#[test]
fn test_layer_delete_in_a_bucket_reaches_other_clones() {
    let world = Bucketed::new();
    let (_a, one) = world.ci_clone();
    let (_b, two) = world.ci_clone();
    world.ok(&one, &["pull"]);
    world.ok(&two, &["pull"]);
    world.ok(&one, &["layer", "upsert", "pr-9"]);
    world.ok(&two, &["layer", "check", "pr-9"]);

    world.ok(&one, &["layer", "delete", "pr-9"]);

    assert_eq!(world.run(&two, &["layer", "check", "pr-9"]).code, 2, "the deletion travelled");
}

fn add_module_op() -> Value {
    json!([{"op": "add_node", "node": {
        "id": "m4", "kind": "module", "name": "m4", "parent_id": "s1", "tags": [], "contract": "", "code_refs": []}}])
}

#[test]
fn test_layer_promote_folds_the_changes_into_the_model_and_is_idempotent() {
    let repo = services();
    let ops = ops_file(repo.path(), &add_module_op());
    ok(&repo, &["layer", "upsert", "pr-1", "--ops", &ops]);

    let promoted = ok(&repo, &["layer", "promote", "pr-1", "--format", "json"]).json();
    assert_eq!(promoted["action"], "promoted");
    assert_eq!(promoted["state"], "merged");
    assert_eq!(promoted["folded"]["nodes"]["added"], 1);
    assert!(repo.path().join(".cel/nodes/m4.json").exists());
    assert_eq!(repo.cel(&["check"]).code, 0);

    let again = ok(&repo, &["layer", "promote", "pr-1", "--format", "json"]).json();
    assert_eq!(again["action"], "already_merged");
    assert!(again.get("folded").is_none());
}

#[test]
fn test_layer_promote_waits_for_the_branches_of_every_codebase() {
    let repo = Fixture::new();
    repo.write("a.ts", "1\n").commit("one");
    repo.git(&["checkout", "-q", "-b", "feat"]);
    repo.write("b.ts", "2\n");
    repo.commit("two");
    let commit = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
    repo.git(&["checkout", "-q", "main"]);
    repo.share_model_with_api();
    repo.git(&["update-ref", "refs/remotes/origin/main", "main"]);
    let ops = json!([{"op": "add_node", "node": {
        "id": "m", "kind": "module", "name": "m", "parent_id": null, "tags": [], "contract": "", "code_refs": []}}]);
    let upsert = cel_in(repo.path(), &["layer", "upsert", "pr-1", "--ops", &ops_file(repo.path(), &ops)]);
    assert_eq!(upsert.code, 0, "{}", upsert.stderr);
    let store = repo.opened().store().layer_store().unwrap();
    let see = |api_merged: bool| {
        let record = store.get("pr-1").unwrap().unwrap();
        let branch = |codebase: &str, merged| cel_app::LinkedBranch {
            codebase: codebase.into(),
            branch: "feat".into(),
            commit: commit.clone(),
            merged,
        };
        let branches = vec![branch("api", api_merged), branch("web", false)];
        store.put(cel_app::LayerRecord { branches, ..record }).unwrap();
    };
    let refused = |names: &str| {
        let run = cel_in(repo.path(), &["layer", "promote", "pr-1"]);
        assert!(run.code == 1 && run.stderr.contains(&format!("not merged yet: {names}")), "{}", run.stderr);
    };
    see(false);
    refused("api feat, web feat");
    // Merged here, which this run sees for itself; of the other repository it knows what is stored.
    repo.git(&["update-ref", "refs/remotes/origin/main", "feat"]);
    refused("api feat");
    see(true);
    assert_eq!(cel_in(repo.path(), &["layer", "promote", "pr-1", "--format", "json"]).json()["action"], "promoted");
    assert_eq!(repo.stored_node("m").name, "m");

    let stale = || cel_in(repo.path(), &["check", "--json"]).stdout.matches("stale-model").count();
    assert_eq!(stale(), 0, "saved from this very commit");
    repo.write("c.ts", "3\n");
    repo.commit("three");
    assert_eq!(stale(), 1);
    repo.git(&["remote", "set-url", "origin", "https://h/api"]);
    assert_eq!(stale(), 0, "no save was made in the other repository yet");
}

#[test]
fn test_layer_promote_finishes_a_run_that_wrote_the_model_but_did_not_mark_the_layer() {
    let repo = services();
    let ops = ops_file(repo.path(), &add_module_op());
    ok(&repo, &["layer", "upsert", "pr-1", "--ops", &ops]);
    repo.write(
        ".cel/nodes/m4.json",
        &format!("{}\n", serde_json::to_string_pretty(&add_module_op()[0]["node"]).expect("json")),
    );

    let promoted = ok(&repo, &["layer", "promote", "pr-1", "--format", "json"]).json();

    assert_eq!(promoted["action"], "promoted");
    assert_eq!(promoted["folded"]["nodes"]["added"], 0);
}

#[test]
fn test_layer_promote_refuses_what_cannot_be_promoted() {
    let repo = services();
    let ops = ops_file(
        repo.path(),
        &json!([{"op": "add_node", "node": {
        "id": "orphan", "kind": "module", "name": "orphan", "parent_id": "s1", "tags": [], "contract": "", "code_refs": []}}]),
    );
    ok(&repo, &["layer", "upsert", "gone", "--ops", &ops]);
    ok(&repo, &["layer", "abandon", "gone"]);
    let abandoned = repo.cel(&["layer", "promote", "gone"]);
    assert_eq!(abandoned.code, 1, "{}{}", abandoned.stdout, abandoned.stderr);
    assert!(abandoned.stderr.contains("abandoned"), "{}", abandoned.stderr);

    let dangling = ops_file(
        repo.path(),
        &json!([{"op": "add_node", "node": {
        "id": "d1", "kind": "module", "name": "d1", "parent_id": "s2", "tags": [], "contract": "", "code_refs": []}}]),
    );
    ok(&repo, &["layer", "upsert", "pr-2", "--ops", &dangling]);
    for id in ["s2", "n1", "n2", "n3"] {
        fs::remove_file(repo.path().join(format!(".cel/nodes/{id}.json"))).expect("remove node");
    }
    let unfit = repo.cel(&["layer", "promote", "pr-2"]);
    assert_eq!(unfit.code, 1, "{}{}", unfit.stdout, unfit.stderr);
    assert!(!repo.path().join(".cel/nodes/d1.json").exists());

    assert_eq!(repo.cel(&["layer", "promote", "nope"]).code, 2);
}
