mod common;

use cel_app::{AppChange, Error};
use cel_core::{PlanNodeId, PlanOp, PlanStatus, ReleaseError, ReleaseOp, ReleaseStatus};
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

fn finish(h: &Harness, plan: &str) {
    h.app.apply_plan_ops(plan, &task("t")).expect("add");
    let set = |id: &str, status| PlanOp::SetStatus { id: nid(id), status };
    h.app
        .apply_plan_ops(
            plan,
            &[set("t", PlanStatus::InProgress), set("t", PlanStatus::Done), set("complete", PlanStatus::Done)],
        )
        .expect("finish");
}

#[test]
fn test_a_release_collects_plans_and_ships_only_when_all_are_complete() {
    let h = harness();
    let mut events = h.app.subscribe();
    h.app.create_release("r1", "Release one", "why").expect("create");
    assert!(matches!(h.app.create_release("r1", "again", ""), Err(Error::ReleaseExists(_))));
    h.app.create_release_plan("r1", "api", "API", "").expect("plan");
    h.app.create_release_plan("r1", "ui", "UI", "").expect("plan");
    assert_eq!(h.app.get_release("r1").expect("get").status, ReleaseStatus::Planned);

    finish(&h, "api");
    let view = h.app.get_release("r1").expect("get");
    assert_eq!(view.status, ReleaseStatus::InProgress);
    assert_eq!(view.plans.len(), 2);
    assert!(matches!(h.app.ship_release("r1"), Err(Error::ReleaseNotReady { status: ReleaseStatus::InProgress, .. })));

    finish(&h, "ui");
    assert_eq!(h.app.get_release("r1").expect("get").status, ReleaseStatus::Ready);
    let shipped = h.app.ship_release("r1").expect("ship");
    assert_eq!(shipped.status, ReleaseStatus::Shipped);
    assert!(shipped.release.shipped_at.is_some());
    assert!(matches!(h.app.ship_release("r1"), Err(Error::InvalidRelease(ReleaseError::Shipped))));
    assert!(matches!(h.app.create_release_plan("r1", "late", "Late", ""), Err(Error::ReleaseShipped(_))));
    assert!(matches!(
        h.app.apply_plan_ops("api", &[PlanOp::SetRelease { release: None }]),
        Err(Error::ReleaseShipped(_))
    ));

    let mut changes = Vec::new();
    while let Ok(event) = events.try_recv() {
        changes.push(event.change);
    }
    assert!(changes.contains(&AppChange::ReleaseChanged { name: "r1".into() }));
}

#[test]
fn test_a_blocked_plan_keeps_a_complete_release_from_being_ready_and_needs_must_be_members() {
    let h = harness();
    h.app.create_release("r", "R", "").expect("create");
    h.app.create_release_plan("r", "a", "A", "").expect("plan");
    h.app.create_release_plan("r", "b", "B", "").expect("plan");
    h.app.create_plan("outsider", "Out", "").expect("plan");
    let need = |plan: &str, needs: &str| ReleaseOp::AddNeed { plan: plan.into(), needs: needs.into() };
    let view = h.app.update_release("r", &[need("b", "a")]).expect("need");
    assert_eq!(view.release.needs.len(), 1);
    assert!(matches!(h.app.update_release("r", &[need("a", "outsider")]), Err(Error::NeedNotInRelease { .. })));
    assert!(matches!(
        h.app.update_release("r", &[need("a", "b")]),
        Err(Error::InvalidRelease(ReleaseError::NeedCycle))
    ));

    h.app.apply_plan_ops("a", &task("t")).expect("add");
    h.app.apply_plan_ops("a", &[PlanOp::SetStatus { id: nid("t"), status: PlanStatus::InProgress }]).expect("go");
    h.app.apply_plan_ops("a", &[PlanOp::Block { id: nid("t"), question: "which?".into() }]).expect("block");
    assert_eq!(h.app.get_release("r").expect("get").status, ReleaseStatus::InProgress);
}

#[test]
fn test_plans_move_between_releases_and_only_top_level_plans_move() {
    let h = harness();
    h.app.create_release("r1", "R1", "").expect("create");
    h.app.create_release("r2", "R2", "").expect("create");
    h.app.create_plan("p", "P", "").expect("plan");
    assert_eq!(h.app.list_plans().expect("list")[0].release, None);

    h.app.apply_plan_ops("p", &[PlanOp::SetRelease { release: Some("r1".into()) }]).expect("join");
    assert_eq!(h.app.get_release("r1").expect("get").plans.len(), 1);
    h.app.apply_plan_ops("p", &[PlanOp::SetRelease { release: Some("r2".into()) }]).expect("move");
    assert!(h.app.get_release("r1").expect("get").plans.is_empty());
    assert!(matches!(
        h.app.apply_plan_ops("p", &[PlanOp::SetRelease { release: Some("ghost".into()) }]),
        Err(Error::UnknownRelease(_))
    ));
    assert!(matches!(h.app.delete_release("r2"), Err(Error::ReleaseInUse { .. })));

    h.app.apply_plan_ops("p", &task("step")).expect("add");
    let kid = cel_app::PlanParent { plan: "p".into(), node: nid("step") };
    let child = h.app.create_child_plan(&kid, "kid", "Kid", "").expect("child");
    assert_eq!(child.release, None);
    let summaries = h.app.list_plans().expect("list");
    assert_eq!(summaries.iter().find(|s| s.name == "kid").and_then(|s| s.release.clone()).as_deref(), Some("r2"));
    assert!(matches!(
        h.app.apply_plan_ops("kid", &[PlanOp::SetRelease { release: Some("r1".into()) }]),
        Err(Error::PlanNotTopLevel { .. })
    ));
    assert_eq!(h.app.get_release("r2").expect("get").plans.len(), 2, "the child ships with its parent");

    h.app.apply_plan_ops("p", &[PlanOp::SetRelease { release: None }]).expect("leave");
    h.app.delete_release("r2").expect("now empty");
    assert!(matches!(h.app.get_release("r2"), Err(Error::UnknownRelease(_))));
}
