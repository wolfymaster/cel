mod common;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use cel_app::{App, AppChange, AppConfig, Error, InMemoryLayerStore, NeverMerged, PlanStore, PlanSummary, RepoConfig};
use cel_core::{Id, LayerLink, PlanNodeId, PlanOp, PlanStatus};
use common::*;

fn nid(raw: &str) -> PlanNodeId {
    PlanNodeId::new(raw).expect("test ids are valid")
}

fn task(id: &str) -> Vec<PlanOp> {
    vec![
        PlanOp::AddNode { id: nid(id), title: id.to_owned(), notes: String::new() },
        PlanOp::RemoveEdge { from: nid("start"), to: nid("complete") },
        PlanOp::AddEdge { from: nid("start"), to: nid(id) },
        PlanOp::AddEdge { from: nid(id), to: nid("complete") },
    ]
}

fn app_with(plans: PlanStore) -> App<FakeClock, CountingEntropy> {
    let clock = FakeClock::default();
    clock.set(1_000);
    App::new(
        Arc::new(InMemoryLayerStore::new()),
        Arc::new(NeverMerged),
        clock,
        CountingEntropy(0),
        AppConfig::default(),
    )
    .expect("app")
    .with_plans(plans)
}

#[test]
fn test_plan_lifecycle_in_memory_with_events() {
    let h = harness();
    let mut events = h.app.subscribe();
    h.app.create_plan("p1", "First", "why").expect("create");
    assert!(matches!(h.app.create_plan("p1", "again", ""), Err(Error::PlanExists(_))));
    h.app.apply_plan_ops("p1", &task("a")).expect("add");
    let plan =
        h.app.apply_plan_ops("p1", &[PlanOp::SetStatus { id: nid("a"), status: PlanStatus::InProgress }]).expect("go");
    assert_eq!(plan.description, "why");
    assert_eq!(h.app.get_plan("p1").expect("get"), plan);
    assert_eq!(
        h.app.list_plans().expect("list"),
        [PlanSummary { name: "p1".into(), title: "First".into(), done: 0, total: 1 }]
    );
    h.app.delete_plan("p1").expect("delete");
    assert!(matches!(h.app.get_plan("p1"), Err(Error::UnknownPlan(_))));
    assert!(matches!(h.app.delete_plan("p1"), Err(Error::UnknownPlan(_))));
    for _ in 0..4 {
        let event = events.try_recv().expect("event");
        assert_eq!((event.layer, event.change), (None, AppChange::PlanChanged { name: "p1".into() }));
    }
    assert!(events.try_recv().is_err(), "failed calls publish nothing");
}

#[test]
fn test_plan_refusals_change_nothing() {
    let h = harness();
    h.app.create_plan("p1", "First", "").expect("create");
    let before = h.app.get_plan("p1").expect("get");
    assert!(matches!(h.app.apply_plan_ops("p1", &task("a")[..1]), Err(Error::InvalidPlan(_))));
    assert!(matches!(h.app.apply_plan_ops("ghost", &[]), Err(Error::UnknownPlan(_))));
    assert!(matches!(h.app.create_plan("bad/name", "t", ""), Err(Error::InvalidPlan(_))));
    assert!(matches!(h.app.get_plan("../x"), Err(Error::InvalidPlan(_))));
    let bad_link = PlanOp::LinkLayer {
        id: nid("start"),
        link: Some(LayerLink { layer: "..".into(), node: Id::new("n").unwrap() }),
    };
    assert!(matches!(h.app.apply_plan_ops("p1", &[bad_link]), Err(Error::InvalidLayerName { .. })));
    assert_eq!(h.app.get_plan("p1").expect("get"), before);
}

#[test]
fn test_plans_persist_as_files_and_survive_a_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let plans_dir = dir.path().join("cel/plans");
    let app = app_with(PlanStore::in_dir(plans_dir.clone()));
    app.create_plan("p1", "First", "").expect("create");
    app.apply_plan_ops("p1", &task("a")).expect("add");
    assert!(plans_dir.join("p1.json").is_file());

    let restarted = app_with(PlanStore::in_dir(plans_dir.clone()));
    assert_eq!(restarted.get_plan("p1").expect("get").nodes.len(), 3);
    assert_eq!(restarted.list_plans().expect("list").len(), 1);

    fs::write(plans_dir.join("p2.json"), "{").expect("plant");
    assert!(matches!(restarted.get_plan("p2"), Err(Error::StoreLayout { .. })));
    fs::write(plans_dir.join("p3.json"), fs::read(plans_dir.join("p1.json")).expect("read")).expect("plant");
    assert!(matches!(restarted.get_plan("p3"), Err(Error::StoreLayout { .. })), "file name must match plan name");

    restarted.delete_plan("p1").expect("delete");
    assert!(!plans_dir.join("p1.json").exists());
}

#[test]
fn test_live_repo_app_keeps_plans_in_the_git_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    for (path, text) in files_of(&base_model()) {
        let target = dir.path().join(path);
        fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        fs::write(target, text).expect("write");
    }
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "cel"]);

    let (app, _watcher) = live_in_repo(dir.path(), RepoConfig::default(), AppConfig::default()).expect("start");
    app.create_plan("p1", "First", "").expect("create");
    assert!(Path::new(&dir.path().join(".git/cel/plans/p1.json")).is_file());
    assert!(!dir.path().join(".cel/plans").exists());
}
