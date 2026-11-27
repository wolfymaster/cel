//! Two developers sharing a model through a remote, driven through the command line: init, push,
//! pull, merge, conflicts, locks, status and the way out through export and import. Every remote
//! is a local bare repository, every run has its own home directory, nothing touches the network.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use canvas_app::{Services, StoreEnv, StoreSpec};
use canvas_cli::Repo;
use canvas_core::{Id, Kind, Model, Node, deserialize_canvas};
use common::{Fixture, Run, canvas_with_home, ts_repo};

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
        canvas_with_home(&self.project, self.home.path(), &full)
    }

    fn ok(&self, args: &[&str]) -> Run {
        let run = self.run(args);
        assert_eq!(run.code, 0, "{args:?}: {}{}", run.stdout, run.stderr);
        run
    }

    /// Changes the model through the library, as a curation run would.
    fn edit(&self, change: impl FnOnce(&mut Model)) {
        let home = self.home.path().to_path_buf();
        let env = StoreEnv { config_home: Some(home.clone()), data_home: Some(home.clone()), home: Some(home) };
        let spec: StoreSpec = self.spec.parse().expect("spec");
        let repo = Repo::open_resolved(&self.project, Some(&spec), None, &env, Services::system().expect("services"))
            .expect("open");
        let base = repo.working_model().expect("read").expect("a model");
        let old = deserialize_canvas(&base.files).expect("load").canvas.model;
        let mut new = old.clone();
        change(&mut new);
        repo.write_canvas(&base, &old, &new).expect("write");
    }

    fn git(&self, args: &[&str]) -> String {
        Fixture::git_at(&self.project, args)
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
    for (name, spec_for) in [("sidecar", sidecar as fn(&Path) -> String), ("hidden-refs", hidden_origin)] {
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
        let exported = fs::read_to_string(
            latest_version(&parent.path().join("export-a"), "main").join(".canvas/nodes/alpha.json"),
        )
        .expect("alpha");
        assert!(exported.contains("Alpha by A"), "{name}: {exported}");
        let beta =
            fs::read_to_string(latest_version(&parent.path().join("export-a"), "main").join(".canvas/nodes/beta.json"))
                .expect("beta");
        assert!(beta.contains("Beta by B"), "{name}: {beta}");
    }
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
    let parent = tempfile::tempdir().expect("temp dir");
    let (a, b) = shared_base(parent.path(), sidecar);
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
}

#[test]
fn test_remote_cli_a_stale_push_says_to_pull() {
    let parent = tempfile::tempdir().expect("temp dir");
    let (a, b) = shared_base(parent.path(), sidecar);
    a.edit(|m| set_node(m, "alpha", "Alpha by A"));
    a.ok(&["push"]);
    b.edit(|m| set_node(m, "beta", "Beta by B"));

    let stale = b.run(&["push"]);
    assert_eq!(stale.code, 1, "{}{}", stale.stdout, stale.stderr);
    assert!(stale.stderr.contains("canvas pull"), "{}", stale.stderr);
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
    let keys = ["\"branch\"", "\"conflicts\"", "\"freshness\"", "\"lock\"", "\"lock_mode\"", "\"sync\""];
    let positions: Vec<usize> =
        keys.iter().map(|key| text.find(key).unwrap_or_else(|| panic!("{key} in {text}"))).collect();
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "keys are sorted: {text}");
    let value: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(value["branch"], "main");
    assert_eq!(value["lock"], serde_json::Value::Null);
    assert_eq!(value["lock_mode"], "atomic");
    assert_eq!(value["freshness"]["state"], "current");
}

#[test]
fn test_remote_cli_init_stamps_lineage_and_leaves_git_config_alone_for_a_sidecar() {
    let parent = tempfile::tempdir().expect("temp dir");
    let (a, _b) = two_devs(parent.path(), sidecar);
    let before = a.git(&["config", "--local", "--list"]);
    a.ok(&["init"]);
    assert_eq!(a.git(&["config", "--local", "--list"]), before, "init changes no git config for a sidecar");

    let clones = fs::read_dir(a.home.path().join("canvas/sidecars")).expect("clone dir");
    let clone = clones.into_iter().next().expect("one clone").expect("entry").path();
    let message = Fixture::git_at(&clone, &["log", "-1", "--format=%B", "refs/heads/main"]);
    assert!(message.contains("Canvas-Serial: 1"), "{message}");
    let lineage = message.lines().find_map(|l| l.strip_prefix("Canvas-Lineage: ")).expect("lineage");
    assert!(lineage.len() == 32 && lineage.chars().all(|c| c.is_ascii_hexdigit()), "{lineage}");
}

#[test]
fn test_remote_cli_hidden_refs_init_adds_the_layer_refspecs_only_there() {
    let parent = tempfile::tempdir().expect("temp dir");
    let (a, _b) = two_devs(parent.path(), hidden_origin);
    a.ok(&["init"]);
    let fetch = a.git(&["config", "--get-all", "remote.origin.fetch"]);
    assert!(fetch.contains("refs/canvas/layers"), "{fetch}");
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
        canvas_with_home(repo.path(), home.path(), &full)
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
