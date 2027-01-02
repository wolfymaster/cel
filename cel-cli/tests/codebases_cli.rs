//! `cel codebases add`: a project of one repository becomes one of several, wherever it is written
//! down: every branch's model, the layers and the plans.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use cel_app::{LayerOrigin, LayerRecord, PlanStore, Services, StoreEnv, StoreSpec};
use cel_cli::Repo;
use cel_core::{Cel, Id, LifecycleState, Plan, PlanNode, PlanRef, deserialize_cel, diff, serialize_cel};
use common::{Fixture, Run, cel_in};

const WEB: [&str; 7] = ["codebases", "add", "web", "--url", "https://h/web", "--current", "api"];

struct Project {
    fixture: Fixture,
    /// A local-dir store outside the project, with models on `main` and `feat`.
    store: PathBuf,
    _dir: tempfile::TempDir,
}

impl Project {
    fn new() -> Self {
        let fixture = common::ts_repo();
        fixture.git(&["remote", "add", "origin", "https://h/api"]);
        fixture.init_cel();
        fixture.node("n1", "module", None, &[("src/a.ts", "a")]);
        let dir = tempfile::tempdir().expect("temp dir");
        let store = dir.path().join("store");
        assert_eq!(fixture.cel(&["export", store.to_str().expect("utf8")]).code, 0);
        let project = Self { fixture, store, _dir: dir };

        let mut cel = project.model("main");
        let old = cel.model.clone();
        cel.model.nodes.get_mut(&id("n1")).expect("n1").name = "renamed".to_owned();
        let new = cel.model.clone();
        project.fixture.git(&["switch", "-q", "-c", "feat"]);
        let repo = project.repo();
        repo.create_cel(&serialize_cel(&cel).expect("files")).expect("write");
        let layer = LayerRecord {
            name: "idea".to_owned(),
            origin: LayerOrigin::Draft,
            state: LifecycleState::Drafting,
            changes: diff(&old, &new),
            spec: None,
            spec_base: None,
            created_at: 1,
            updated_at: 1,
            narration: Default::default(),
            branches: Vec::new(),
            pushed: None,
            version: 0,
        };
        repo.store().layer_store().expect("layers").put(layer).expect("put");
        project.fixture.git(&["switch", "-q", "main"]);

        let mut plan = Plan::new("work", "Work").expect("plan");
        let path = PlanRef { codebase: None, path: "src/a.ts".to_owned(), symbol: None, note: None };
        plan.nodes[0].refs = vec![path.clone(), PlanRef { codebase: Some("ios".to_owned()), ..path }];
        project.plans().create(&plan).expect("create");
        project
    }

    fn repo(&self) -> Repo {
        let env = StoreEnv { config_home: None, data_home: None, home: None, user: None };
        let spec: StoreSpec = format!("local-dir:{}", self.store.display()).parse().expect("spec");
        Repo::open_resolved(self.fixture.path(), Some(&spec), None, &env, Services::system().expect("services"))
            .expect("open")
    }

    fn plans(&self) -> PlanStore {
        PlanStore::open(&**self.repo().store(), &self.fixture.path().join(".git")).expect("plans").0
    }

    fn cel(&self, args: &[&str]) -> Run {
        let spec = format!("local-dir:{}", self.store.display());
        let mut full = vec!["--project", self.fixture.path().to_str().expect("utf8"), "--store", &spec];
        full.extend_from_slice(args);
        cel_in(self.fixture.path(), &full)
    }

    fn model(&self, branch: &str) -> Cel {
        let files = self.repo().cel_at(branch).expect("read").expect("model");
        deserialize_cel(&files).expect("load").cel
    }

    fn backups(&self) -> usize {
        fs::read_dir(self.fixture.path().join(".git/cel/backups")).map_or(0, Iterator::count)
    }

    /// Everything names `api`, except what named another codebase already.
    fn assert_added(&self) {
        for branch in ["main", "feat"] {
            let cel = self.model(branch);
            let listed = cel.manifest.as_ref().expect("manifest").codebases();
            assert_eq!(listed.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["api", "web"], "{branch}");
            assert_eq!(listed[0].repo, "https://h/api");
            assert_eq!(cel.model.nodes[&id("n1")].code_refs[0].codebase.as_deref(), Some("api"), "{branch}");
        }
        assert_eq!(self.model("feat").model.nodes[&id("n1")].name, "renamed");
        let layer = self.repo().store().layer_store().expect("layers").get("idea").expect("get").expect("idea");
        assert_eq!(layer.changes, diff(&self.model("main").model, &self.model("feat").model));
        let PlanNode { refs, .. } = &self.plans().get("work").expect("get").expect("plan").nodes[0];
        assert_eq!(refs.iter().map(|r| r.codebase.as_deref()).collect::<Vec<_>>(), [Some("api"), Some("ios")]);
    }
}

fn id(raw: &str) -> Id {
    Id::new(raw).expect("id")
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("mkdir");
    for entry in fs::read_dir(from).expect("read") {
        let entry = entry.expect("entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            copy(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copy");
        }
    }
}

#[test]
fn test_add_names_the_first_codebase_in_models_layers_and_plans_after_a_backup() {
    let project = Project::new();
    let run = project.cel(&WEB);
    assert_eq!(run.code, 0, "{}", run.stderr);
    project.assert_added();
    assert!(project.cel(&["codebases", "list"]).stdout.contains("web  https://h/web"));
    let check = project.cel(&["check"]);
    assert!(!check.stdout.contains("-codebase]"), "{}", check.stdout);

    let kept = fs::read_dir(project.fixture.path().join(".git/cel/backups")).expect("backups").next().expect("one");
    let kept = kept.expect("entry").path();
    let plan = PlanStore::in_dir(kept.join("plans")).get("work").expect("get").expect("plan");
    assert_eq!(plan.nodes[0].refs[0].codebase, None);
    let old = Project { store: kept.join("store"), ..project };
    assert!(old.model("feat").manifest.expect("manifest").codebases().is_empty());
}

#[test]
fn test_add_can_be_repeated_and_finishes_a_run_that_was_cut_short() {
    let project = Project::new();
    let before = project._dir.path().join("before");
    copy(&project.store, &before);
    assert_eq!(project.cel(&WEB).code, 0);
    // As if it had stopped before the models were written: the plans are done, the store is not.
    fs::remove_dir_all(&project.store).expect("remove");
    copy(&before, &project.store);
    assert_eq!(project.cel(&WEB).code, 0);
    project.assert_added();

    let backups = project.backups();
    let again = project.cel(&WEB);
    assert_eq!((again.code, again.stdout.as_str()), (0, "web is listed already\n"));
    assert_eq!(project.backups(), backups, "nothing to change needs no backup");
}

#[test]
fn test_add_changes_nothing_when_the_model_would_sit_inside_a_codebase_or_a_value_is_wrong() {
    let project = Project::new();
    let inside = project.fixture.cel(&WEB);
    assert_ne!(inside.code, 0);
    assert!(inside.stderr.contains("api"), "{}", inside.stderr);
    for wrong in [
        ["codebases", "add", "Web App", "--url", "https://h/web", "--current", "api"],
        ["codebases", "add", "web", "--url", "/srv/web", "--current", "api"],
        ["codebases", "add", "web", "--url", "https://h/web", "--current", "web"],
    ] {
        assert_ne!(project.cel(&wrong).code, 0, "{wrong:?}");
    }
    assert_eq!(project.backups(), 0);
    assert!(project.model("main").manifest.expect("manifest").codebases().is_empty());
    assert_eq!(project.plans().get("work").expect("get").expect("plan").nodes[0].refs[0].codebase, None);
}
