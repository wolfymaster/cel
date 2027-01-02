//! Two developers sharing a model through a remote, driven through the command line: init, push,
//! pull, merge, conflicts, locks, status and the way out through export and import. Every remote
//! is a local bare repository, every run has its own home directory, nothing touches the network.

mod common;
#[allow(dead_code, reason = "each test binary uses a different subset of the test server")]
#[path = "../../cel-app/tests/common/s3_server.rs"]
mod s3_server;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use std::time::Duration;

use cel_app::{
    BranchName, LayerOrigin, LayerRecord, LockId, LockOperation, LockRequest, Services, StoreEnv, StoreSpec,
};
use cel_cli::Repo;
use cel_core::{Id, Kind, LifecycleState, Model, Node, deserialize_cel};
use common::{Fixture, Run, cel_with_env, cel_with_home, ts_repo};
use s3_server::S3Server;

const BUCKET: &str = "cel-models";
/// Fake credentials every developer's runs carry; the test server does not check signatures.
const FAKE_AWS: [(&str, &str); 2] = [("AWS_ACCESS_KEY_ID", "AKIATESTKEYID"), ("AWS_SECRET_ACCESS_KEY", "test-secret")];

/// The system services with the fake AWS credentials as the environment a store reads.
fn services() -> Services {
    Services::system()
        .expect("services")
        .with_env(|name| FAKE_AWS.iter().find(|(known, _)| *known == name).map(|(_, value)| OsString::from(*value)))
}

/// A bare repository, the shared place of one test.
fn bare(parent: &Path, name: &str) -> PathBuf {
    let path = parent.join(name);
    fs::create_dir_all(&path).expect("mkdir");
    Fixture::git_at(&path, &["init", "-q", "--bare", "-b", "main"]);
    path
}

/// One developer: a clone of the project, a home directory of their own, and the store they chose.
struct Dev {
    project: PathBuf,
    home: tempfile::TempDir,
    spec: String,
    _keep: Option<Fixture>,
    _clone_parent: Option<tempfile::TempDir>,
}

impl Dev {
    fn run(&self, args: &[&str]) -> Run {
        let project = self.project.to_str().expect("utf8");
        let mut full = vec!["--project", project, "--store", &self.spec];
        full.extend_from_slice(args);
        cel_with_env(&self.project, self.home.path(), &FAKE_AWS, &full)
    }

    fn ok(&self, args: &[&str]) -> Run {
        let run = self.run(args);
        assert_eq!(run.code, 0, "{args:?}: {}{}", run.stdout, run.stderr);
        run
    }

    /// Changes the model through the library, as a curation run would.
    fn edit(&self, change: impl FnOnce(&mut Model)) {
        let home = self.home.path().to_path_buf();
        let env =
            StoreEnv { config_home: Some(home.clone()), data_home: Some(home.clone()), home: Some(home), user: None };
        let spec: StoreSpec = self.spec.parse().expect("spec");
        let repo = Repo::open_resolved(&self.project, Some(&spec), None, &env, services()).expect("open");
        let base = repo.working_model().expect("read").expect("a model");
        let old = deserialize_cel(&base.files).expect("load").cel.model;
        let mut new = old.clone();
        change(&mut new);
        repo.write_cel(&base, &old, &new).expect("write");
    }

    fn git(&self, args: &[&str]) -> String {
        Fixture::git_at(&self.project, args)
    }

    fn repo(&self) -> Repo {
        let home = self.home.path().to_path_buf();
        let env =
            StoreEnv { config_home: Some(home.clone()), data_home: Some(home.clone()), home: Some(home), user: None };
        let spec: StoreSpec = self.spec.parse().expect("spec");
        Repo::open_resolved(&self.project, Some(&spec), None, &env, services()).expect("open")
    }

    /// Creates the draft layer record `name`, or moves it to `state`, in this developer's store.
    fn put_draft(&self, name: &str, state: LifecycleState) {
        let layers = self.repo().store().layer_store().expect("layer store");
        let version = layers.get(name).expect("get").map_or(0, |record| record.version);
        let record = LayerRecord {
            name: name.to_owned(),
            origin: LayerOrigin::Draft,
            state,
            changes: Default::default(),
            spec: None,
            spec_base: None,
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_000,
            narration: Default::default(),
            branches: Vec::new(),
            pushed: None,
            version,
        };
        layers.put(record).expect("put");
    }

    fn draft_state(&self, name: &str) -> Option<LifecycleState> {
        self.repo().store().layer_store().expect("layer store").get(name).expect("get").map(|record| record.state)
    }
}

fn node(id: &str, name: &str) -> Node {
    Node {
        id: Id::new(id).expect("id"),
        kind: Kind::new("module").expect("kind"),
        name: name.to_owned(),
        parent_id: None,
        tags: Vec::new(),
        contract: String::new(),
        code_refs: Vec::new(),
        notes: String::new(),
        props: Default::default(),
    }
}

fn set_node(model: &mut Model, id: &str, name: &str) {
    model.nodes.insert(Id::new(id).expect("id"), node(id, name));
}

/// Two developers of one project, whose clones share `code.git`, each with the store `spec_for`
/// names. The first has made a commit and pushed it.
fn two_devs(parent: &Path, spec_for: impl Fn(&Path) -> String) -> (Dev, Dev) {
    let code = bare(parent, "code.git");
    let first = ts_repo();
    first.git(&["remote", "add", "origin", code.to_str().expect("utf8")]);
    first.git(&["push", "-q", "origin", "main"]);
    let clone_parent = tempfile::tempdir().expect("temp dir");
    let second_path = clone_parent.path().join("second");
    Fixture::git_at(
        clone_parent.path(),
        &["clone", "-q", code.to_str().expect("utf8"), second_path.to_str().expect("utf8")],
    );
    let a = Dev {
        project: first.path().to_path_buf(),
        home: tempfile::tempdir().expect("temp dir"),
        spec: spec_for(parent),
        _keep: Some(first),
        _clone_parent: None,
    };
    let b = Dev {
        project: second_path,
        home: tempfile::tempdir().expect("temp dir"),
        spec: spec_for(parent),
        _keep: None,
        _clone_parent: Some(clone_parent),
    };
    (a, b)
}

fn sidecar(parent: &Path) -> String {
    format!("sidecar:{}", bare(parent, "models.git").display())
}

fn hidden_origin(_parent: &Path) -> String {
    "hidden-refs:origin".to_owned()
}

/// The spec of the object-store over `server`'s bucket.
fn object_spec(server: &S3Server) -> String {
    format!(
        "object-store:s3://{}/models?endpoint={}&path_style=true&allow_http=true",
        server.bucket(),
        server.endpoint()
    )
}

/// Runs `body` once per backend that shares models through a remote, each with a fresh bucket for
/// the object-store; `skip` names the backends a test leaves out.
fn for_each_remote(skip: &[&str], mut body: impl FnMut(&str, &dyn Fn(&Path) -> String, Option<&S3Server>)) {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let object = |_: &Path| object_spec(&server);
    for (name, spec_for) in [
        ("sidecar", &sidecar_with_spare_head as &dyn Fn(&Path) -> String),
        ("hidden-refs", &hidden_origin),
        ("object-store", &object),
    ] {
        if !skip.contains(&name) {
            body(name, spec_for, (name == "object-store").then_some(&server));
        }
    }
}

fn status_json(dev: &Dev, fetch: bool) -> serde_json::Value {
    let mut args = vec!["status", "--json"];
    if fetch {
        args.push("--fetch");
    }
    dev.ok(&args).json()
}

/// A shared base: the first developer's model with two nodes, pushed and pulled by the second.
fn shared_base(parent: &Path, spec_for: impl Fn(&Path) -> String) -> (Dev, Dev) {
    let (a, b) = two_devs(parent, spec_for);
    a.ok(&["init"]);
    a.edit(|m| {
        set_node(m, "alpha", "Alpha");
        set_node(m, "beta", "Beta");
    });
    a.ok(&["push"]);
    let pulled = b.ok(&["pull"]);
    assert!(pulled.stdout.contains("took the remote's model"), "{}", pulled.stdout);
    (a, b)
}

#[test]
fn test_remote_cli_disjoint_edits_merge_and_both_sides_end_equal() {
    for_each_remote(&[], |name, spec_for, _| {
        let parent = tempfile::tempdir().expect("temp dir");
        let (a, b) = shared_base(parent.path(), spec_for);
        assert_eq!(status_json(&b, false)["sync"], "in-sync", "{name}");

        a.edit(|m| set_node(m, "alpha", "Alpha by A"));
        a.ok(&["push"]);
        b.edit(|m| set_node(m, "beta", "Beta by B"));
        let diverged = status_json(&b, true);
        assert_eq!(diverged["sync"], "diverged", "{name}: {diverged}");

        let merged = b.ok(&["pull"]);
        assert!(merged.stdout.contains("merged"), "{name}: {}", merged.stdout);
        let after = b.ok(&["push"]);
        assert!(after.stdout.contains("pushed"), "{name}: {}", after.stdout);

        a.ok(&["pull"]);
        assert_eq!(status_json(&a, true)["sync"], "in-sync", "{name}");
        let both = a.ok(&["export", parent.path().join("export-a").to_str().expect("utf8")]);
        assert!(both.stdout.contains("exported 1 branch"), "{name}: {}", both.stdout);
        let exported =
            fs::read_to_string(latest_version(&parent.path().join("export-a"), "main").join(".cel/nodes/alpha.json"))
                .expect("alpha");
        assert!(exported.contains("Alpha by A"), "{name}: {exported}");
        let beta =
            fs::read_to_string(latest_version(&parent.path().join("export-a"), "main").join(".cel/nodes/beta.json"))
                .expect("beta");
        assert!(beta.contains("Beta by B"), "{name}: {beta}");
    });
}

/// The newest `v<n>` directory of `branch` in a local-dir store.
fn latest_version(store: &Path, branch: &str) -> PathBuf {
    let dir = store.join("branches").join(branch);
    let mut versions: Vec<(u64, PathBuf)> = fs::read_dir(&dir)
        .expect("branch dir")
        .filter_map(|e| {
            let e = e.expect("entry");
            let n = e.file_name().to_str()?.strip_prefix('v')?.parse().ok()?;
            Some((n, e.path()))
        })
        .collect();
    versions.sort();
    versions.pop().expect("a version").1
}

#[test]
fn test_remote_cli_same_element_conflicts_block_push_until_pull_theirs() {
    for_each_remote(&["hidden-refs"], |_, spec_for, _| {
        let parent = tempfile::tempdir().expect("temp dir");
        let (a, b) = shared_base(parent.path(), spec_for);
        a.edit(|m| set_node(m, "beta", "Beta by A"));
        a.ok(&["push"]);
        b.edit(|m| set_node(m, "beta", "Beta by B"));

        let pulled = b.run(&["pull"]);
        assert_eq!(pulled.code, 1, "{}{}", pulled.stdout, pulled.stderr);
        assert!(pulled.stdout.contains("node:beta"), "{}", pulled.stdout);

        let status = b.ok(&["status"]);
        assert!(status.stdout.contains("conflicts: 1") && status.stdout.contains("node:beta"), "{}", status.stdout);

        let push = b.run(&["push"]);
        assert_eq!(push.code, 1, "{}{}", push.stdout, push.stderr);
        assert!(push.stdout.contains("node:beta") && push.stdout.contains("blocked"), "{}", push.stdout);

        b.ok(&["pull", "--theirs"]);
        let settled = status_json(&b, false);
        assert_eq!(settled["conflicts"], serde_json::json!([]), "{settled}");
        assert_eq!(settled["sync"], "in-sync", "{settled}");
    });
}

#[test]
fn test_remote_cli_a_stale_push_says_to_pull() {
    for_each_remote(&["hidden-refs"], |_, spec_for, _| {
        let parent = tempfile::tempdir().expect("temp dir");
        let (a, b) = shared_base(parent.path(), spec_for);
        a.edit(|m| set_node(m, "alpha", "Alpha by A"));
        a.ok(&["push"]);
        b.edit(|m| set_node(m, "beta", "Beta by B"));

        let stale = b.run(&["push"]);
        assert_eq!(stale.code, 1, "{}{}", stale.stdout, stale.stderr);
        assert!(stale.stderr.contains("cel pull"), "{}", stale.stderr);
    });
}

#[test]
fn test_remote_cli_force_unlock_on_a_git_store_says_locks_are_atomic() {
    let parent = tempfile::tempdir().expect("temp dir");
    let (a, _b) = shared_base(parent.path(), sidecar);
    let run = a.run(&["force-unlock", "0123456789abcdef0123456789abcdef"]);
    assert_eq!(run.code, 1, "{}{}", run.stdout, run.stderr);
    assert!(run.stderr.contains("atomic"), "{}", run.stderr);
    let bad = a.run(&["force-unlock", "not-an-id"]);
    assert_eq!(bad.code, 2, "{}", bad.stderr);
}

#[test]
fn test_remote_cli_status_json_has_a_stable_shape() {
    let parent = tempfile::tempdir().expect("temp dir");
    let (a, _b) = shared_base(parent.path(), sidecar);
    let text = a.ok(&["status", "--json"]).stdout;
    let keys = [
        "\"branch\"",
        "\"branches_unfetched\"",
        "\"conflicts\"",
        "\"freshness\"",
        "\"lock\"",
        "\"lock_mode\"",
        "\"records\"",
        "\"records_unfetched\"",
        "\"sync\"",
    ];
    let positions: Vec<usize> =
        keys.iter().map(|key| text.find(key).unwrap_or_else(|| panic!("{key} in {text}"))).collect();
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "keys are sorted: {text}");
    let value: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(value["branch"], "main");
    assert_eq!(value["lock"], serde_json::Value::Null);
    assert_eq!(value["lock_mode"], "atomic");
    assert_eq!(value["freshness"]["state"], "current");
    assert_eq!(value["records"], serde_json::json!({"ahead": [], "behind": [], "diverged": []}));
    assert_eq!(value["branches_unfetched"], serde_json::json!([]));
    assert_eq!(value["records_unfetched"], serde_json::json!([]));
}

#[test]
fn test_remote_cli_status_names_the_layer_records_that_are_not_level_with_the_remote() {
    for_each_remote(&["hidden-refs"], |_, spec_for, _| {
        let parent = tempfile::tempdir().expect("temp dir");
        let (a, _b) = shared_base(parent.path(), spec_for);
        a.put_draft("plan", LifecycleState::Drafting);
        assert_eq!(
            status_json(&a, false)["records"],
            serde_json::json!({"ahead": ["drafts/plan"], "behind": [], "diverged": []})
        );
        let text = a.ok(&["status"]).stdout;
        assert!(text.contains("layer records: 1 ahead (push sends them)"), "{text}");
        a.ok(&["push"]);
        assert!(!a.ok(&["status"]).stdout.contains("layer records"), "nothing to say when level");
    });
}

#[test]
fn test_remote_cli_status_of_a_branch_nothing_is_stored_for_reports_it_and_exits_zero() {
    for_each_remote(&["hidden-refs"], |_, spec_for, _| {
        let parent = tempfile::tempdir().expect("temp dir");
        let (a, b) = two_devs(parent.path(), spec_for);
        for args in [&["status"][..], &["status", "--json"]] {
            let run = b.ok(args);
            assert!(run.stdout.contains("not-stored"), "{args:?}: {}", run.stdout);
        }
        let text = b.ok(&["status"]).stdout;
        assert!(text.contains("cel status --fetch") && text.contains("cel pull"), "a hint: {text}");

        a.ok(&["init"]);
        a.ok(&["push"]);
        assert!(b.ok(&["status", "--fetch"]).stdout.contains("remote-only"));
    });
}

/// A sidecar whose own `HEAD` names a branch no model uses: git refuses to delete the current branch.
fn sidecar_with_spare_head(parent: &Path) -> String {
    let models = bare(parent, "models.git");
    Fixture::git_at(&models, &["symbolic-ref", "HEAD", "refs/heads/trunk"]);
    format!("sidecar:{}", models.display())
}

#[test]
fn test_delete_model_is_pushed_and_the_other_developer_loses_it_on_pull() {
    for_each_remote(&["hidden-refs"], |_, spec_for, _| {
        let parent = tempfile::tempdir().expect("temp dir");
        let (a, b) = shared_base(parent.path(), spec_for);

        let deleted = b.ok(&["delete-model"]);
        assert!(deleted.stdout.contains("the next `cel push` deletes it"), "{}", deleted.stdout);
        assert!(b.ok(&["status"]).stdout.contains("ahead"), "the deletion is waiting to be pushed");
        let pushed = b.ok(&["push"]);
        assert!(pushed.stdout.contains("deleted the remote's model"), "{}", pushed.stdout);

        let pulled = a.ok(&["pull"]);
        assert!(pulled.stdout.contains("the remote deleted this model"), "{}", pulled.stdout);
        assert!(a.ok(&["status"]).stdout.contains("not-stored"));
    });
}

#[test]
fn test_delete_model_of_a_model_never_pulled_stays_local() {
    for_each_remote(&["hidden-refs"], |_, spec_for, _| {
        let parent = tempfile::tempdir().expect("temp dir");
        let (a, b) = two_devs(parent.path(), spec_for);
        a.ok(&["init"]);
        a.ok(&["push"]);
        b.ok(&["init"]);

        let deleted = b.ok(&["delete-model"]);
        assert!(!deleted.stdout.contains("push"), "nothing to push: {}", deleted.stdout);
        assert!(a.ok(&["status", "--fetch"]).stdout.contains("in-sync"), "a teammate's model is untouched");
        let again = b.run(&["delete-model"]);
        assert_eq!(again.code, 2, "{}{}", again.stdout, again.stderr);
    });
}

#[test]
fn test_delete_model_in_the_in_repo_store_points_at_git() {
    let project = ts_repo();
    let home = tempfile::tempdir().expect("temp dir");
    let path = project.path().to_str().expect("utf8");
    let init = cel_with_home(project.path(), home.path(), &["--project", path, "init"]);
    assert_eq!(init.code, 0, "{}{}", init.stdout, init.stderr);
    let run = cel_with_home(project.path(), home.path(), &["--project", path, "delete-model"]);
    assert_eq!(run.code, 1, "{}{}", run.stdout, run.stderr);
    assert!(run.stderr.contains("delete .cel/ with git"), "{}", run.stderr);
    assert!(project.path().join(".cel").exists());
}

#[test]
fn test_remote_cli_init_stamps_lineage_and_leaves_git_config_alone_for_a_sidecar() {
    let parent = tempfile::tempdir().expect("temp dir");
    let (a, _b) = two_devs(parent.path(), sidecar);
    let before = a.git(&["config", "--local", "--list"]);
    a.ok(&["init"]);
    assert_eq!(a.git(&["config", "--local", "--list"]), before, "init changes no git config for a sidecar");

    let clones = fs::read_dir(a.home.path().join("cel/sidecars")).expect("clone dir");
    let clone = clones.into_iter().next().expect("one clone").expect("entry").path();
    let message = Fixture::git_at(&clone, &["log", "-1", "--format=%B", "refs/heads/main"]);
    assert!(message.contains("Cel-Serial: 1"), "{message}");
    let lineage = message.lines().find_map(|l| l.strip_prefix("Cel-Lineage: ")).expect("lineage");
    assert!(lineage.len() == 32 && lineage.chars().all(|c| c.is_ascii_hexdigit()), "{lineage}");
}

#[test]
fn test_remote_cli_hidden_refs_init_adds_the_layer_refspecs_only_there() {
    let parent = tempfile::tempdir().expect("temp dir");
    let (a, _b) = two_devs(parent.path(), hidden_origin);
    a.ok(&["init"]);
    let fetch = a.git(&["config", "--get-all", "remote.origin.fetch"]);
    assert!(fetch.contains("refs/cel/layers"), "{fetch}");
}

#[test]
fn test_remote_cli_a_local_dir_store_has_no_remote() {
    let repo = ts_repo();
    let store = tempfile::tempdir().expect("temp dir");
    let spec = format!("local-dir:{}", store.path().display());
    let project = repo.path().to_str().expect("utf8");
    let home = tempfile::tempdir().expect("temp dir");
    let run = |args: &[&str]| {
        let mut full = vec!["--project", project, "--store", spec.as_str()];
        full.extend_from_slice(args);
        cel_with_home(repo.path(), home.path(), &full)
    };
    assert_eq!(run(&["init"]).code, 0);
    for command in ["pull", "push", "status"] {
        let result = run(&[command]);
        assert_eq!(result.code, 2, "{command}: {}{}", result.stdout, result.stderr);
        assert!(result.stderr.contains("no remote"), "{command}: {}", result.stderr);
    }
}

#[test]
fn test_remote_cli_diff_compares_two_branches_of_a_store() {
    let repo = ts_repo();
    let store = tempfile::tempdir().expect("temp dir");
    let spec = format!("local-dir:{}", store.path().display());
    let home = tempfile::tempdir().expect("temp dir");
    let dev = Dev { project: repo.path().to_path_buf(), home, spec, _keep: None, _clone_parent: None };
    dev.ok(&["init"]);
    repo.git(&["switch", "-q", "-c", "feat/x"]);
    dev.ok(&["init"]);
    dev.edit(|m| set_node(m, "extra", "Extra"));
    let diff = dev.ok(&["diff", "main", "feat/x", "--format", "json"]);
    assert_eq!(diff.json()["added"], serde_json::json!(["node:extra"]), "{}", diff.stdout);
}

/// Every file under `dir` by relative path.
fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, found: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                walk(root, &path, found);
            } else {
                let relative = path.strip_prefix(root).expect("inside").display().to_string();
                found.insert(relative, fs::read(&path).expect("read"));
            }
        }
    }
    let mut found = BTreeMap::new();
    walk(dir, dir, &mut found);
    found
}

/// A project with a model of three nodes in its own `.cel/` and a draft layer record.
fn in_repo_project() -> Fixture {
    let project = ts_repo();
    project.init_cel();
    project.node("api", "service", None, &[]).node("db", "store", None, &[]).node("cache", "module", Some("api"), &[]);
    let repo = Repo::open(project.path(), Services::system().expect("services")).expect("open");
    let layers = cel_app::GitLayerStore::new(repo.cel_repo().clone());
    cel_app::LayerStore::put(
        &layers,
        cel_app::LayerRecord {
            name: "idea".to_owned(),
            origin: cel_app::LayerOrigin::Draft,
            state: cel_core::LifecycleState::Drafting,
            changes: Default::default(),
            spec: Some("# Idea\n\nA spec.\n".to_owned()),
            spec_base: None,
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_000,
            narration: Default::default(),
            branches: Vec::new(),
            pushed: None,
            version: 0,
        },
    )
    .expect("record");
    project
}

fn export_of(dev: &Dev, dir: &Path) {
    dev.ok(&["export", dir.to_str().expect("utf8")]);
}

#[test]
fn test_export_and_import_round_trip_the_canonical_bytes_through_every_store() {
    let parent = tempfile::tempdir().expect("temp dir");
    let project = in_repo_project();
    let original = tree(&project.path().join(".cel"));
    let first = parent.path().join("first");
    let out = project.cel(&["export", first.to_str().expect("utf8")]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(tree(&latest_version(&first, "main").join(".cel")), original, "export keeps every byte");
    assert!(first.join("layers/idea").is_dir(), "the layer record travels");

    let server = S3Server::start(BUCKET).expect("s3 server");
    let targets = [
        ("object-store", object_spec(&server)),
        ("local-dir", format!("local-dir:{}", parent.path().join("target").display())),
        ("hidden-refs", "hidden-refs:".to_owned()),
        ("sidecar", sidecar(parent.path())),
    ];
    for (name, spec) in targets {
        let home = tempfile::tempdir().expect("temp dir");
        let dev = Dev { project: project.path().to_path_buf(), home, spec, _keep: None, _clone_parent: None };
        let imported = dev.ok(&["import", first.to_str().expect("utf8")]);
        assert!(imported.stdout.contains("main: created"), "{name}: {}", imported.stdout);
        let again = dev.ok(&["import", first.to_str().expect("utf8")]);
        assert!(again.stdout.contains("main: unchanged"), "{name}: importing twice changes nothing: {}", again.stdout);

        let second = parent.path().join(format!("second-{name}"));
        export_of(&dev, &second);
        assert_eq!(tree(&latest_version(&second, "main").join(".cel")), original, "{name}");
        let spec_text = fs::read_to_string(second.join("layers/idea/v1/spec.md")).expect("spec");
        assert!(spec_text.contains("A spec."), "{name}: {spec_text}");

        let fresh = ts_repo();
        let back = fresh.cel(&["import", second.to_str().expect("utf8")]);
        assert_eq!(back.code, 0, "{name}: {}", back.stderr);
        assert_eq!(tree(&fresh.path().join(".cel")), original, "{name}: and back into the project's own files");
    }
}

#[test]
fn test_export_refuses_a_directory_that_is_not_empty() {
    let project = in_repo_project();
    let dir = tempfile::tempdir().expect("temp dir");
    fs::write(dir.path().join("keep"), "x").expect("write");
    let run = project.cel(&["export", dir.path().to_str().expect("utf8")]);
    assert_eq!(run.code, 1, "{}{}", run.stdout, run.stderr);
    assert!(run.stderr.contains("not empty"), "{}", run.stderr);
    assert_eq!(fs::read_to_string(dir.path().join("keep")).expect("read"), "x");
}

#[test]
fn test_import_refuses_a_different_model_unless_replace_and_changes_nothing_when_refusing() {
    let parent = tempfile::tempdir().expect("temp dir");
    let project = in_repo_project();
    let original = tree(&project.path().join(".cel"));
    let first = parent.path().join("first");
    project.cel(&["export", first.to_str().expect("utf8")]);
    let dev = Dev {
        project: project.path().to_path_buf(),
        home: tempfile::tempdir().expect("temp dir"),
        spec: format!("local-dir:{}", parent.path().join("target").display()),
        _keep: None,
        _clone_parent: None,
    };
    dev.ok(&["import", first.to_str().expect("utf8")]);
    dev.edit(|m| set_node(m, "extra", "Extra"));

    let refused = dev.run(&["import", first.to_str().expect("utf8")]);
    assert_eq!(refused.code, 1, "{}{}", refused.stdout, refused.stderr);
    assert!(
        refused.stderr.contains("--replace") && refused.stderr.contains("nothing was imported"),
        "{}",
        refused.stderr
    );
    let kept = parent.path().join("kept");
    export_of(&dev, &kept);
    assert!(latest_version(&kept, "main").join(".cel/nodes/extra.json").is_file(), "the edit is still there");

    dev.ok(&["import", "--replace", first.to_str().expect("utf8")]);
    let replaced = parent.path().join("replaced");
    export_of(&dev, &replaced);
    assert_eq!(tree(&latest_version(&replaced, "main").join(".cel")), original);
}

#[test]
fn test_import_into_the_in_repo_store_takes_only_the_checked_out_branch() {
    let parent = tempfile::tempdir().expect("temp dir");
    let project = in_repo_project();
    project.git(&["add", "-A"]);
    project.git(&["commit", "-q", "-m", "model"]);
    project.git(&["switch", "-q", "-c", "feat/x"]);
    project.node("extra", "module", None, &[]);
    project.git(&["add", "-A"]);
    project.git(&["commit", "-q", "-m", "more"]);
    let both = parent.path().join("both");
    assert_eq!(project.cel(&["export", both.to_str().expect("utf8")]).code, 0);
    assert!(both.join("branches/feat%2Fx").is_dir() && both.join("branches/main").is_dir());

    let fresh = ts_repo();
    let run = fresh.cel(&["import", both.to_str().expect("utf8")]);
    assert_eq!(run.code, 1, "{}{}", run.stdout, run.stderr);
    assert!(run.stderr.contains("feat/x") && run.stderr.contains("checked-out"), "{}", run.stderr);
    assert!(!fresh.path().join(".cel").exists(), "a refused import writes nothing");
}

#[test]
fn test_import_after_editing_an_export_settles_the_conflicts_of_a_pull() {
    for_each_remote(&["hidden-refs"], |_, spec_for, _| {
        let parent = tempfile::tempdir().expect("temp dir");
        let (a, b) = shared_base(parent.path(), spec_for);
        a.edit(|m| set_node(m, "beta", "Beta by A"));
        a.ok(&["push"]);
        b.edit(|m| set_node(m, "beta", "Beta by B"));
        assert_eq!(b.run(&["pull"]).code, 1);
        assert_eq!(b.run(&["push"]).code, 1);

        let dir = parent.path().join("resolve");
        export_of(&b, &dir);
        let beta = latest_version(&dir, "main").join(".cel/nodes/beta.json");
        let text = fs::read_to_string(&beta).expect("beta");
        fs::write(&beta, text.replace("Beta by B", "Beta resolved")).expect("edit");

        let refused = b.run(&["import", dir.to_str().expect("utf8")]);
        assert_eq!(refused.code, 1, "an edit is a different model: {}{}", refused.stdout, refused.stderr);
        b.ok(&["import", "--replace", dir.to_str().expect("utf8")]);
        let status = status_json(&b, false);
        assert_eq!(status["conflicts"], serde_json::json!([]), "{status}");
        b.ok(&["push"]);
        a.ok(&["pull"]);
        let check = parent.path().join("check");
        export_of(&a, &check);
        let merged = fs::read_to_string(latest_version(&check, "main").join(".cel/nodes/beta.json")).expect("beta");
        assert!(merged.contains("Beta resolved"), "{merged}");
    });
}

#[test]
fn test_layer_records_both_sides_advanced_are_reported_and_model_pushes_keep_working() {
    for_each_remote(&[], |name, spec_for, _| {
        let parent = tempfile::tempdir().expect("temp dir");
        let (a, b) = shared_base(parent.path(), spec_for);
        a.put_draft("plan", LifecycleState::Drafting);
        a.edit(|m| set_node(m, "alpha", "Alpha by a"));
        a.ok(&["push"]);
        b.ok(&["pull"]);
        assert_eq!(b.draft_state("plan"), Some(LifecycleState::Drafting), "{name}: the record travelled");

        // Both advance the same record; b's push goes first.
        b.put_draft("plan", LifecycleState::Proposed);
        b.edit(|m| set_node(m, "beta", "Beta by b"));
        b.ok(&["push"]);
        a.put_draft("plan", LifecycleState::Approved);
        a.edit(|m| set_node(m, "gamma", "Gamma by a"));
        let stale = a.run(&["push"]);
        assert_ne!(stale.code, 0, "{name}: {}{}", stale.stdout, stale.stderr);

        let pulled = a.ok(&["pull"]);
        assert!(pulled.stdout.contains("layer record") && pulled.stdout.contains("plan"), "{name}: {}", pulled.stdout);
        let pushed = a.ok(&["push"]);
        assert!(pushed.stdout.contains("pushed"), "{name}: {}", pushed.stdout);
        assert!(
            pushed.stdout.contains("changed on both sides") && pushed.stdout.contains("lifecycle state"),
            "{name}: reported with its reason: {}",
            pushed.stdout
        );
        assert_eq!(a.draft_state("plan"), Some(LifecycleState::Approved), "{name}: a keeps its own");

        b.ok(&["pull"]);
        assert_eq!(b.draft_state("plan"), Some(LifecycleState::Proposed), "{name}: b's was not overwritten");
        b.edit(|m| set_node(m, "delta", "Delta by b"));
        b.ok(&["push"]);
        a.ok(&["pull"]);
    });
}

#[test]
fn test_import_replace_of_an_unchanged_export_keeps_mine_and_settles_the_conflicts() {
    for_each_remote(&["hidden-refs"], |_, spec_for, _| {
        let parent = tempfile::tempdir().expect("temp dir");
        let (a, b) = shared_base(parent.path(), spec_for);
        a.edit(|m| set_node(m, "beta", "Beta by A"));
        a.ok(&["push"]);
        b.edit(|m| set_node(m, "beta", "Beta by B"));
        assert_eq!(b.run(&["pull"]).code, 1);

        let dir = parent.path().join("keep-mine");
        export_of(&b, &dir);
        let kept = b.ok(&["import", "--replace", dir.to_str().expect("utf8")]);
        assert!(kept.stdout.contains("1 conflict(s) marked resolved"), "{}", kept.stdout);
        assert_eq!(status_json(&b, false)["conflicts"], serde_json::json!([]));
        b.ok(&["push"]);
    });
}

/// A draft layer record whose commit holds nothing, which no layer store can read.
fn plant_broken_record(project: &Fixture) {
    let empty = project.git(&["hash-object", "-t", "tree", "-w", "--stdin", "--literally"]);
    let commit = project.git(&["commit-tree", empty.trim(), "-m", "broken"]);
    project.git(&["update-ref", "refs/cel/drafts/broken", commit.trim()]);
}

#[test]
fn test_export_exits_one_and_names_the_layer_records_it_could_not_read() {
    let parent = tempfile::tempdir().expect("temp dir");
    let project = in_repo_project();
    plant_broken_record(&project);
    let dir = parent.path().join("out");
    let run = project.cel(&["export", dir.to_str().expect("utf8")]);
    assert_eq!(run.code, 1, "{}{}", run.stdout, run.stderr);
    assert!(run.stderr.contains("broken") && run.stderr.contains("was not exported"), "{}", run.stderr);
    assert!(dir.join("layers/idea").is_dir(), "the readable record is still exported");
    let leftovers: Vec<_> = fs::read_dir(parent.path()).expect("read").flatten().map(|e| e.file_name()).collect();
    assert_eq!(leftovers, ["out"], "no staging directory is left beside the export");
}

#[test]
fn test_import_exits_one_and_names_the_layer_records_it_skipped() {
    let parent = tempfile::tempdir().expect("temp dir");
    let project = in_repo_project();
    let dir = parent.path().join("out");
    assert_eq!(project.cel(&["export", dir.to_str().expect("utf8")]).code, 0);
    let record = dir.join("layers/idea/v1/record.json");
    fs::write(&record, "not json").expect("corrupt");

    let fresh = ts_repo();
    let run = fresh.cel(&["import", dir.to_str().expect("utf8")]);
    assert_eq!(run.code, 1, "{}{}", run.stdout, run.stderr);
    assert!(run.stderr.contains("idea") && run.stderr.contains("was not imported"), "{}", run.stderr);
    assert!(run.stdout.contains("main: created"), "the model still lands: {}", run.stdout);
}

#[test]
fn test_import_of_a_directory_that_is_not_a_store_is_refused_before_anything_is_read() {
    let project = in_repo_project();
    let stray = tempfile::tempdir().expect("temp dir");
    let empty = project.cel(&["import", stray.path().to_str().expect("utf8")]);
    assert_eq!(empty.code, 2, "{}{}", empty.stdout, empty.stderr);
    assert!(empty.stderr.contains("cel-store.json"), "{}", empty.stderr);
    fs::write(stray.path().join("notes.txt"), "x").expect("write");
    let full = project.cel(&["import", stray.path().to_str().expect("utf8")]);
    assert_eq!(full.code, 2, "{}{}", full.stdout, full.stderr);
    assert!(full.stderr.contains("not a cel store"), "{}", full.stderr);
}

#[test]
fn test_the_help_of_the_store_commands_says_what_they_do_in_plain_words() {
    let project = in_repo_project();
    let cases = [
        (vec!["backend", "set", "--help"], "nothing is fetched"),
        (vec!["export", "--help"], "does not exist yet or is empty"),
        (vec!["import", "--help"], "a directory `cel export` wrote"),
    ];
    for (args, expected) in cases {
        let run = project.cel(&args);
        assert_eq!(run.code, 0, "{args:?}: {}", run.stderr);
        assert!(run.stdout.contains(expected), "{args:?}: {}", run.stdout);
    }
}

/// The `record.json` of the one layer record an export holds for `name`.
fn exported_record(export: &Path, name: &str) -> PathBuf {
    let versions: Vec<PathBuf> = fs::read_dir(export.join("layers").join(name))
        .expect("layer dir")
        .map(|entry| entry.expect("entry").path())
        .collect();
    assert_eq!(versions.len(), 1, "{versions:?}");
    versions[0].join("record.json")
}

#[test]
fn test_export_and_import_keep_narration_and_refuse_a_narration_only_difference() {
    let parent = tempfile::tempdir().expect("temp dir");
    let project = in_repo_project();
    let repo = Repo::open(project.path(), Services::system().expect("services")).expect("open");
    let layers = cel_app::GitLayerStore::new(repo.cel_repo().clone());
    let record = cel_app::LayerStore::get(&layers, "idea").expect("get").expect("idea exists");
    let narration = cel_app::Narration {
        description: Some(cel_app::Description {
            text: "Explains the idea.".to_owned(),
            author: "agent".to_owned(),
            updated_at: 1_700_000_001_000,
            changes_digest: "xxh3:0000000000000000".to_owned(),
        }),
        annotations: Vec::new(),
    };
    cel_app::LayerStore::put(&layers, LayerRecord { narration, ..record }).expect("narrate");

    let first = parent.path().join("first");
    assert_eq!(project.cel(&["export", first.to_str().expect("utf8")]).code, 0);
    let exported = fs::read_to_string(exported_record(&first, "idea")).expect("record");
    assert!(exported.contains("\"version\": 2") && exported.contains("Explains the idea."), "{exported}");

    let dev = Dev {
        project: project.path().to_path_buf(),
        home: tempfile::tempdir().expect("temp dir"),
        spec: format!("local-dir:{}", parent.path().join("target").display()),
        _keep: None,
        _clone_parent: None,
    };
    dev.ok(&["import", first.to_str().expect("utf8")]);
    let second = parent.path().join("second");
    export_of(&dev, &second);
    let kept = fs::read_to_string(exported_record(&second, "idea")).expect("record");
    assert!(kept.contains("Explains the idea."), "narration survives the round trip: {kept}");
    dev.ok(&["import", first.to_str().expect("utf8")]);

    let record_file = exported_record(&first, "idea");
    fs::write(&record_file, exported.replace("Explains the idea.", "Explains it differently.")).expect("edit");
    let refused = dev.run(&["import", first.to_str().expect("utf8")]);
    assert_eq!(refused.code, 1, "{}{}", refused.stdout, refused.stderr);
    assert!(refused.stderr.contains("--replace") && refused.stderr.contains("idea"), "{}", refused.stderr);
    dev.ok(&["import", "--replace", first.to_str().expect("utf8")]);
    let third = parent.path().join("third");
    export_of(&dev, &third);
    let replaced = fs::read_to_string(exported_record(&third, "idea")).expect("record");
    assert!(replaced.contains("Explains it differently."), "{replaced}");
}

/// Two developers of one project sharing a fresh bucket, with the server that holds it.
fn two_devs_over_a_bucket(parent: &Path) -> (Dev, Dev, S3Server) {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let spec = object_spec(&server);
    let (a, b) = two_devs(parent, |_| spec.clone());
    (a, b, server)
}

/// Takes the lock on `main` in the bucket as another process would; `now_ms` is when it was taken,
/// and it holds for `ttl` from then.
fn hold_lock(dev: &Dev, owner: &str, now_ms: u64, ttl: Duration) -> LockId {
    let id: LockId = dev.repo().services().lineage().expect("lineage").to_string().parse().expect("a 32 hex id");
    let on = BranchName::new("main").expect("branch");
    let repo = dev.repo();
    let remote = repo.store().remote().expect("a remote");
    remote
        .acquire(&LockRequest { id: &id, branch: &on, owner, operation: LockOperation::Push, now_ms, ttl })
        .expect("acquire")
        .expect("an explicit lock");
    id
}

#[test]
fn test_object_store_cli_publishes_then_a_second_developer_catches_up() {
    let parent = tempfile::tempdir().expect("temp dir");
    let (a, b, server) = two_devs_over_a_bucket(parent.path());
    a.ok(&["init"]);
    assert_eq!(status_json(&a, false)["sync"], "local-only");
    let pushed = a.ok(&["push"]);
    assert!(pushed.stdout.contains("push main: pushed"), "{}", pushed.stdout);
    assert!(server.keys().iter().any(|key| key.starts_with("models/")), "the model is in the bucket");
    assert_eq!(status_json(&a, false)["sync"], "in-sync");

    assert_eq!(status_json(&b, true)["sync"], "remote-only");
    assert!(b.ok(&["pull"]).stdout.contains("took the remote's model"));

    a.edit(|m| set_node(m, "alpha", "Alpha"));
    a.ok(&["push"]);
    let behind = status_json(&b, true);
    assert_eq!(behind["sync"], "behind", "{behind}");
    assert!(b.ok(&["pull"]).stdout.contains("took the remote's model"));
    assert_eq!(status_json(&b, true)["sync"], "in-sync");
    assert_eq!(status_json(&b, true)["lock"], serde_json::Value::Null);
}

#[test]
fn test_object_store_cli_a_held_lock_blocks_a_push_and_names_its_owner() {
    let parent = tempfile::tempdir().expect("temp dir");
    let (a, _b, _server) = two_devs_over_a_bucket(parent.path());
    a.ok(&["init"]);
    a.ok(&["push"]);
    a.edit(|m| set_node(m, "alpha", "Alpha"));
    let now = a.repo().services().now_millis();
    hold_lock(&a, "ada", now, Duration::from_secs(600));

    let status = a.ok(&["status"]);
    assert!(status.stdout.contains("lock: held by ada for push"), "{}", status.stdout);
    let blocked = a.run(&["push"]);
    assert_ne!(blocked.code, 0, "{}{}", blocked.stdout, blocked.stderr);
    assert!(blocked.stderr.contains("ada"), "{}", blocked.stderr);
}

#[test]
fn test_object_store_cli_an_expired_lock_is_taken_over_by_the_next_push() {
    let parent = tempfile::tempdir().expect("temp dir");
    let (a, _b, _server) = two_devs_over_a_bucket(parent.path());
    a.ok(&["init"]);
    a.ok(&["push"]);
    a.edit(|m| set_node(m, "alpha", "Alpha"));
    hold_lock(&a, "ada", 1_000, Duration::from_secs(60));

    let pushed = a.ok(&["push"]);
    assert!(pushed.stdout.contains("pushed"), "{}", pushed.stdout);
    assert_eq!(status_json(&a, true)["lock"], serde_json::Value::Null, "the push released what it took");
}

#[test]
fn test_object_store_cli_force_unlock_clears_a_lock_and_says_what_it_was() {
    let parent = tempfile::tempdir().expect("temp dir");
    let (a, _b, _server) = two_devs_over_a_bucket(parent.path());
    a.ok(&["init"]);
    a.ok(&["push"]);
    let now = a.repo().services().now_millis();
    let id = hold_lock(&a, "ada", now, Duration::from_secs(600));

    let cleared = a.ok(&["force-unlock", &id.to_string()]);
    assert!(cleared.stdout.contains(&format!("cleared lock {id} on main: held by ada for push")), "{}", cleared.stdout);
    assert_eq!(status_json(&a, false)["lock"], serde_json::Value::Null);
    let again = a.run(&["force-unlock", &id.to_string()]);
    assert_eq!(again.code, 2, "{}{}", again.stdout, again.stderr);
    assert!(again.stderr.contains("no lock with id"), "{}", again.stderr);
}

#[test]
fn test_remote_cli_plans_follow_an_object_store_and_come_out_of_the_git_directory() {
    let server = S3Server::start("cel-cli-plans").expect("server");
    let parent = tempfile::tempdir().expect("temp dir");
    let spec = object_spec(&server);
    let (a, b) = shared_base(parent.path(), |_: &Path| spec.clone());
    let in_repo = |args: &[&str]| {
        let mut full = vec!["--project", a.project.to_str().expect("utf8"), "--store", "in-repo"];
        full.extend_from_slice(args);
        cel_with_env(&a.project, a.home.path(), &FAKE_AWS, &full)
    };
    assert_eq!(in_repo(&["plans", "create", "work", "--title", "Work"]).code, 0);

    assert!(a.ok(&["plans", "list"]).stdout.contains("work"), "a plan made before the store was chosen is there");
    assert!(a.ok(&["status"]).stdout.contains("plans and releases: 1 ahead (push sends them)"));
    let pushed = a.ok(&["push"]).stdout;
    assert!(pushed.contains("pushed 1 plan(s) or release(s) too"), "{pushed}");
    assert!(!b.ok(&["plans", "list"]).stdout.contains("work"));
    b.ok(&["pull"]);
    assert!(b.ok(&["plans", "list"]).stdout.contains("work"));
}

#[test]
fn test_export_and_import_carry_plans_and_releases_and_stop_on_a_name_clash() {
    let parent = tempfile::tempdir().expect("temp dir");
    let project = in_repo_project();
    assert_eq!(project.cel(&["plans", "create", "work", "--title", "Work"]).code, 0);
    assert_eq!(project.cel(&["releases", "create", "spring", "--title", "Spring"]).code, 0);
    let first = parent.path().join("first");
    let exported = project.cel(&["export", first.to_str().expect("utf8")]);
    assert_eq!(exported.code, 0, "{}", exported.stderr);
    assert!(exported.stdout.contains("2 plan(s) or release(s)"), "{}", exported.stdout);

    let server = S3Server::start(BUCKET).expect("s3 server");
    let targets = [
        object_spec(&server),
        format!("local-dir:{}", parent.path().join("target").display()),
        "hidden-refs:".to_owned(),
        "in-repo".to_owned(),
    ];
    for spec in targets {
        let fresh = ts_repo();
        let dev = Dev {
            project: fresh.path().to_path_buf(),
            home: tempfile::tempdir().expect("temp dir"),
            spec: spec.clone(),
            _keep: None,
            _clone_parent: None,
        };
        let import = ["import", first.to_str().expect("utf8")];
        let imported = dev.ok(&import).stdout;
        assert!(imported.contains("plan work: created\nrelease spring: created"), "{spec}: {imported}");
        assert!(!dev.ok(&import).stdout.contains("work"), "{spec}: importing twice changes nothing");

        let second = tempfile::tempdir().expect("temp dir");
        export_of(&dev, second.path());
        assert_eq!(tree(&second.path().join("plans")), tree(&first.join("plans")), "{spec}");
    }
}

#[test]
fn test_import_refuses_plans_and_releases_that_differ_unless_replace() {
    let parent = tempfile::tempdir().expect("temp dir");
    let project = in_repo_project();
    let create = |repo: &Fixture, title: &str| {
        assert_eq!(repo.cel(&["plans", "create", "work", "--title", title]).code, 0);
        assert_eq!(repo.cel(&["releases", "create", "spring", "--title", title]).code, 0);
    };
    create(&project, "Exported");
    assert_eq!(project.cel(&["plans", "create", "other", "--title", "Other"]).code, 0);
    let dir = parent.path().join("out");
    assert_eq!(project.cel(&["export", dir.to_str().expect("utf8")]).code, 0);

    let fresh = ts_repo();
    create(&fresh, "Here");
    let refused = fresh.cel(&["import", dir.to_str().expect("utf8")]);
    assert_eq!(refused.code, 1, "{}{}", refused.stdout, refused.stderr);
    for clash in ["plan work: the store has a different one", "release spring: the store has a different one"] {
        assert!(refused.stderr.contains(clash), "{}", refused.stderr);
    }
    assert!(!fresh.path().join(".cel").exists(), "a refused import writes no model");
    let kept = fresh.cel(&["plans", "list"]).stdout;
    assert!(kept.contains("Here") && !kept.contains("Other"), "{kept}");

    let replaced = fresh.cel(&["import", "--replace", dir.to_str().expect("utf8")]);
    assert_eq!(replaced.code, 0, "{}", replaced.stderr);
    for line in ["plan other: created", "plan work: replaced", "release spring: replaced"] {
        assert!(replaced.stdout.contains(line), "{}", replaced.stdout);
    }
    assert!(fresh.cel(&["plans", "list"]).stdout.contains("Exported"));
}

#[test]
fn test_export_and_import_of_a_project_with_plans_and_no_model() {
    let parent = tempfile::tempdir().expect("temp dir");
    let project = ts_repo();
    assert_eq!(project.cel(&["plans", "create", "work", "--title", "Work"]).code, 0);
    let dir = parent.path().join("out");
    let exported = project.cel(&["export", dir.to_str().expect("utf8")]);
    assert_eq!(exported.code, 0, "{}", exported.stderr);
    let fresh = ts_repo();
    let imported = fresh.cel(&["import", dir.to_str().expect("utf8")]);
    assert_eq!(imported.code, 0, "{}", imported.stderr);
    assert!(fresh.cel(&["plans", "list"]).stdout.contains("work"));
}

#[test]
fn test_export_and_import_name_the_plans_they_could_not_read() {
    let parent = tempfile::tempdir().expect("temp dir");
    let project = in_repo_project();
    for name in ["bad", "good"] {
        assert_eq!(project.cel(&["plans", "create", name, "--title", name]).code, 0);
    }
    let whole = parent.path().join("whole");
    assert_eq!(project.cel(&["export", whole.to_str().expect("utf8")]).code, 0);
    fs::write(whole.join("plans/bad.json"), "not json").expect("corrupt");
    let fresh = ts_repo();
    let imported = fresh.cel(&["import", whole.to_str().expect("utf8")]);
    assert_eq!(imported.code, 1, "{}{}", imported.stdout, imported.stderr);
    assert!(imported.stderr.contains("plan bad was not imported"), "{}", imported.stderr);
    assert!(imported.stdout.contains("plan good: created"), "{}", imported.stdout);

    fs::write(project.path().join(".git/cel/plans/bad.json"), "not json").expect("corrupt");
    let part = parent.path().join("part");
    let exported = project.cel(&["export", part.to_str().expect("utf8")]);
    assert_eq!(exported.code, 1, "{}{}", exported.stdout, exported.stderr);
    assert!(exported.stderr.contains("plan bad was not exported"), "{}", exported.stderr);
    assert!(part.join("plans/good.json").is_file(), "the readable plan is still exported");
}
