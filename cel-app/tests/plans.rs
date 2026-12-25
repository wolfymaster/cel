mod common;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use cel_app::{
    App, AppChange, AppConfig, BlockedNode, ChatScope, Error, InMemoryLayerStore, MAX_PLAN_TREE_DEPTH, NeverMerged,
    PlanParent, PlanStore, PlanSummary, RepoConfig, Target,
};
use cel_core::{Author, Id, LayerLink, NewMessage, PlanNodeId, PlanOp, PlanStatus, Topic};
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
        [PlanSummary {
            name: "p1".into(),
            title: "First".into(),
            done: 0,
            total: 1,
            parent: None,
            complete: false,
            blocked: Vec::new(),
            unread: 0,
            release: None,
        }]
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

    let p1_bytes = fs::read(plans_dir.join("p1.json")).expect("read");
    restarted.delete_plan("p1").expect("delete");
    assert!(!plans_dir.join("p1.json").exists());
    fs::write(plans_dir.join("p2.json"), "{").expect("plant");
    assert!(matches!(restarted.get_plan("p2"), Err(Error::StoreLayout { .. })));
    fs::write(plans_dir.join("p3.json"), p1_bytes).expect("plant");
    assert!(matches!(restarted.get_plan("p3"), Err(Error::StoreLayout { .. })), "file name must match plan name");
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

fn link(node: &str, plan: Option<&str>) -> PlanOp {
    PlanOp::LinkPlan { id: nid(node), plan: plan.map(str::to_owned) }
}

fn set(node: &str, status: PlanStatus) -> PlanOp {
    PlanOp::SetStatus { id: nid(node), status }
}

/// `root` with a task `a`, linked to the empty plan `kid`.
fn nested() -> Harness {
    let h = harness();
    h.app.create_plan("root", "Root", "").expect("create");
    h.app.apply_plan_ops("root", &task("a")).expect("add");
    h.app.create_plan("kid", "Kid", "").expect("create");
    h.app.apply_plan_ops("root", &[link("a", Some("kid"))]).expect("link");
    h
}

#[test]
fn test_link_refusals_change_nothing() {
    let h = nested();
    h.app.create_plan("other", "Other", "").expect("create");
    h.app.apply_plan_ops("other", &task("x")).expect("add");
    h.app.create_plan("deep", "Deep", "").expect("create");
    h.app.apply_plan_ops("kid", &task("k")).expect("add");
    h.app.apply_plan_ops("kid", &[link("k", Some("deep"))]).expect("link");
    h.app.apply_plan_ops("deep", &task("d")).expect("add");

    type Case = (&'static str, &'static str, PlanOp, fn(&Error) -> bool);
    let cases: Vec<Case> = vec![
        ("unknown plan", "other", link("x", Some("ghost")), |e| matches!(e, Error::UnknownPlan(p) if p == "ghost")),
        (
            "already has a parent",
            "other",
            link("x", Some("kid")),
            |e| matches!(e, Error::PlanHasParent { plan, parent } if plan == "kid" && parent == "root"),
        ),
        (
            "cycle through a grandchild",
            "deep",
            link("d", Some("root")),
            |e| matches!(e, Error::PlanCycle { plan, child } if plan == "deep" && child == "root"),
        ),
        ("self link", "other", link("x", Some("other")), |e| matches!(e, Error::InvalidPlan(_))),
        ("start node", "other", link("start", Some("deep")), |e| matches!(e, Error::InvalidPlan(_))),
    ];
    for (name, plan, op, expected) in cases {
        let before = h.app.get_plan(plan).expect("get");
        let error = h.app.apply_plan_ops(plan, &[op]).expect_err(name);
        assert!(expected(&error), "{name}: {error:?}");
        assert_eq!(h.app.get_plan(plan).expect("get"), before, "{name}");
    }
}

#[test]
fn test_node_with_a_child_plan_is_done_only_when_the_child_is_complete() {
    let h = nested();
    h.app.apply_plan_ops("root", &[set("a", PlanStatus::InProgress)]).expect("go");
    let error = h.app.apply_plan_ops("root", &[set("a", PlanStatus::Done)]).expect_err("child open");
    assert!(
        matches!(error, Error::ChildPlanIncomplete { ref node, ref child } if node.as_str() == "a" && child == "kid")
    );
    assert_eq!(h.app.get_plan("root").expect("get").progress(), (0, 1));

    h.app.apply_plan_ops("kid", &[set("complete", PlanStatus::Done)]).expect("finish child");
    h.app.apply_plan_ops("root", &[set("a", PlanStatus::Done)]).expect("now allowed");
    assert_eq!(h.app.get_plan("root").expect("get").progress(), (1, 1));
}

#[test]
fn test_linking_a_done_node_to_an_open_child_is_refused() {
    let h = harness();
    h.app.create_plan("root", "Root", "").expect("create");
    h.app.apply_plan_ops("root", &task("a")).expect("add");
    h.app.apply_plan_ops("root", &[set("a", PlanStatus::InProgress), set("a", PlanStatus::Done)]).expect("done");
    h.app.create_plan("kid", "Kid", "").expect("create");
    let error = h.app.apply_plan_ops("root", &[link("a", Some("kid"))]).expect_err("open child");
    assert!(matches!(error, Error::ChildPlanIncomplete { .. }), "{error:?}");
}

#[test]
fn test_child_plan_is_in_use_until_unlinked() {
    let h = nested();
    let error = h.app.delete_plan("kid").expect_err("in use");
    assert!(matches!(error, Error::PlanInUse { ref plan, ref parent } if plan == "kid" && parent == "root"));
    h.app.apply_plan_ops("root", &[link("a", None)]).expect("unlink");
    h.app.delete_plan("kid").expect("now free");
}

#[test]
fn test_plan_tree_parent_and_summaries() {
    let h = nested();
    h.app.apply_plan_ops("kid", &task("k")).expect("add");
    let tree = h.app.plan_tree("root").expect("tree");
    assert_eq!((tree.name.as_str(), tree.done, tree.total, tree.complete), ("root", 0, 1, false));
    assert_eq!(tree.children.len(), 1);
    assert_eq!(tree.children[0].node_id, nid("a"));
    assert_eq!((tree.children[0].plan.name.as_str(), tree.children[0].plan.total), ("kid", 1));

    let parent = PlanParent { plan: "root".into(), node: nid("a") };
    assert_eq!(h.app.plan_parent("kid").expect("parent"), Some(parent.clone()));
    assert_eq!(h.app.plan_parent("root").expect("parent"), None);
    assert!(matches!(h.app.plan_parent("ghost"), Err(Error::UnknownPlan(_))));
    assert!(matches!(h.app.plan_tree("ghost"), Err(Error::UnknownPlan(_))));

    let summaries = h.app.list_plans().expect("list");
    let parents: Vec<_> = summaries.iter().map(|s| (s.name.as_str(), s.parent.clone())).collect();
    assert_eq!(parents, [("kid", Some(parent)), ("root", None)]);
}

#[test]
fn test_plan_tree_stops_at_the_depth_limit() {
    let h = harness();
    let names: Vec<String> = (0..MAX_PLAN_TREE_DEPTH + 3).map(|n| format!("p{n}")).collect();
    for name in &names {
        h.app.create_plan(name, name, "").expect("create");
    }
    for pair in names.windows(2) {
        h.app.apply_plan_ops(&pair[0], &task("t")).expect("add");
        h.app.apply_plan_ops(&pair[0], &[link("t", Some(&pair[1]))]).expect("link");
    }
    let tree = h.app.plan_tree("p0").expect("tree");
    let mut level = &tree;
    let mut depth = 0;
    while let Some(child) = level.children.first() {
        level = &child.plan;
        depth += 1;
    }
    assert_eq!(depth, MAX_PLAN_TREE_DEPTH);
}

#[test]
fn test_link_events_reach_both_plans_and_ancestors() {
    let h = nested();
    h.app.create_plan("top", "Top", "").expect("create");
    h.app.apply_plan_ops("top", &task("t")).expect("add");
    h.app.apply_plan_ops("top", &[link("t", Some("root"))]).expect("link");
    let mut events = h.app.subscribe();
    h.app.apply_plan_ops("kid", &[set("complete", PlanStatus::Done)]).expect("finish");
    let mut seen = Vec::new();
    while let Ok(event) = events.try_recv() {
        seen.push(event.change);
    }
    let named = |n: &str| AppChange::PlanChanged { name: n.into() };
    assert_eq!(seen, [named("kid"), named("root"), named("top")]);

    h.app.apply_plan_ops("root", &[link("a", None)]).expect("unlink");
    let mut seen = Vec::new();
    while let Ok(event) = events.try_recv() {
        seen.push(event.change);
    }
    assert_eq!(seen, [named("kid"), named("root"), named("top")], "the unlinked child hears of it too");
}

#[test]
fn test_create_child_plan_is_all_or_nothing() {
    let h = harness();
    h.app.create_plan("root", "Root", "").expect("create");
    h.app.apply_plan_ops("root", &task("a")).expect("add");
    let parent = PlanParent { plan: "root".into(), node: nid("a") };
    let child = h.app.create_child_plan(&parent, "kid", "Kid", "why").expect("child");
    assert_eq!(child.description, "why");
    assert_eq!(h.app.plan_parent("kid").expect("parent"), Some(parent.clone()));

    let mut events = h.app.subscribe();
    let refused = [
        ("fixed node", PlanParent { plan: "root".into(), node: nid("start") }, "second"),
        ("unknown parent plan", PlanParent { plan: "ghost".into(), node: nid("a") }, "third"),
        ("unknown parent node", PlanParent { plan: "root".into(), node: nid("nope") }, "fourth"),
    ];
    for (name, parent, child) in refused {
        assert!(h.app.create_child_plan(&parent, child, "T", "").is_err(), "{name}");
        assert!(matches!(h.app.get_plan(child), Err(Error::UnknownPlan(_))), "{name}: left a plan behind");
    }
    assert!(matches!(h.app.create_child_plan(&parent, "kid", "T", ""), Err(Error::PlanExists(_))));
    assert!(events.try_recv().is_err(), "refusals publish nothing");
}

#[test]
fn test_a_reply_answers_the_blocked_node_and_stays_unread_until_confirmed() {
    let h = harness();
    h.app.create_plan("p", "P", "").expect("create");
    h.app.apply_plan_ops("p", &task("a")).expect("add");
    h.app.apply_plan_ops("p", &[PlanOp::Block { id: nid("a"), question: "which database?".into() }]).expect("block");
    let summary = h.app.list_plans().expect("list").remove(0);
    assert_eq!(
        summary.blocked,
        [BlockedNode { node: nid("a"), title: "a".into(), question: "which database?".into() }]
    );
    h.app.post_plan_message("p", &NewMessage::new(Author::User, Topic::Step(nid("a")), "postgres")).expect("post");
    let summary = h.app.list_plans().expect("list").remove(0);
    assert!(summary.blocked.is_empty() && summary.unread == 1);

    let scope = ChatScope::Plan("p".into());
    let inbox = h.app.plan_inbox(&scope).expect("inbox");
    assert_eq!(inbox.messages[0].message.text, "postgres");
    assert_eq!(inbox.messages[0].message.question.as_deref(), Some("which database?"));
    assert_eq!(h.app.plan_inbox(&scope).expect("again"), inbox, "reading alone loses nothing");

    let mut events = h.app.subscribe();
    h.app.confirm_plan_messages(&inbox.confirmation()).expect("confirm");
    assert!(events.try_recv().is_ok(), "the page learns it was read");
    h.app.confirm_plan_messages(&inbox.confirmation()).expect("again");
    assert!(events.try_recv().is_err(), "a repeat changes nothing");
    assert!(h.app.plan_inbox(&scope).expect("inbox").messages.is_empty());
    assert_eq!(h.app.list_plans().expect("list").remove(0).unread, 0);
}

#[test]
fn test_an_inbox_covers_nested_plans_a_release_or_everything() {
    let h = harness();
    h.app.create_release("r", "R", "").expect("release");
    h.app.create_plan("root", "Root", "").expect("create");
    h.app.apply_plan_ops("root", &task("a")).expect("add");
    h.app.apply_plan_ops("root", &[PlanOp::SetRelease { release: Some("r".into()) }]).expect("join");
    h.app.create_child_plan(&PlanParent { plan: "root".into(), node: nid("a") }, "kid", "Kid", "").expect("kid");
    h.app.create_plan("other", "Other", "").expect("create");
    for name in ["kid", "other"] {
        h.app.post_plan_message(name, &NewMessage::new(Author::User, Topic::Unstated, "hi")).expect("post");
    }
    let cases = [
        (ChatScope::Plan("root".into()), vec!["kid"]),
        (ChatScope::Release("r".into()), vec!["kid"]),
        (ChatScope::All, vec!["kid", "other"]),
    ];
    for (scope, want) in cases {
        let inbox = h.app.plan_inbox(&scope).expect("inbox");
        assert_eq!(inbox.messages.iter().map(|m| m.plan.as_str()).collect::<Vec<_>>(), want, "{scope:?}");
        assert!(!inbox.complete);
    }
    assert!(matches!(h.app.plan_inbox(&ChatScope::Plan("nope".into())), Err(Error::UnknownPlan(_))));
    assert!(matches!(h.app.plan_inbox(&ChatScope::Release("nope".into())), Err(Error::UnknownRelease(_))));
}

#[test]
fn test_chat_refusals_change_nothing_and_publish_nothing() {
    let h = harness();
    h.app.create_plan("p", "P", "").expect("create");
    let mut events = h.app.subscribe();
    assert!(matches!(
        h.app.post_plan_message("p", &NewMessage::new(Author::User, Topic::Unstated, " ")),
        Err(Error::InvalidPlan(_))
    ));
    assert!(matches!(
        h.app.post_plan_message("nope", &NewMessage::new(Author::User, Topic::Unstated, "hi")),
        Err(Error::UnknownPlan(_))
    ));
    assert!(h.app.get_plan("p").expect("get").messages.is_empty());
    assert!(events.try_recv().is_err());
}

#[test]
fn test_the_persons_pick_takes_the_decision_and_tells_the_agent() {
    let h = harness();
    h.app.create_plan("p", "P", "").expect("create");
    let option =
        |id: &str| cel_core::DecisionOption { id: nid(id), label: id.to_uppercase(), description: String::new() };
    h.app
        .apply_plan_ops(
            "p",
            &[
                PlanOp::AddNode { id: nid("x"), title: "x".into(), notes: String::new() },
                PlanOp::AddNode { id: nid("y"), title: "y".into(), notes: String::new() },
                PlanOp::AddDecision {
                    id: nid("d"),
                    question: "Which store?".into(),
                    notes: String::new(),
                    options: vec![option("pg"), option("sqlite")],
                },
                PlanOp::RemoveEdge { from: nid("start"), to: nid("complete") },
                PlanOp::AddEdge { from: nid("start"), to: nid("d") },
                PlanOp::AddBranch { decision: nid("d"), option: nid("pg"), to: nid("x") },
                PlanOp::AddBranch { decision: nid("d"), option: nid("sqlite"), to: nid("y") },
                PlanOp::AddEdge { from: nid("x"), to: nid("complete") },
                PlanOp::AddEdge { from: nid("y"), to: nid("complete") },
            ],
        )
        .expect("fork");
    let mut events = h.app.subscribe();
    assert!(matches!(h.app.decide_plan("p", &nid("d"), &nid("nope")), Err(Error::InvalidPlan(_))));
    assert!(h.app.get_plan("p").expect("get").messages.is_empty(), "a refused pick leaves no trace");

    let plan = h.app.decide_plan("p", &nid("d"), &nid("sqlite")).expect("decide");
    assert_eq!(plan.node(&nid("y")).map(|n| n.status), Some(PlanStatus::Proposed));
    assert_eq!(plan.node(&nid("x")).map(|n| n.status), Some(PlanStatus::Skipped));
    assert_eq!(plan.unread_for_agent().len(), 1);
    assert_eq!(plan.messages[0].text, "I chose \"SQLITE\" for: Which store?");
    assert_eq!(events.try_recv().expect("event").change, AppChange::PlanChanged { name: "p".into() });
    assert!(matches!(h.app.decide_plan("p", &nid("d"), &nid("pg")), Err(Error::InvalidPlan(_))), "taken once");
}

fn say(h: &Harness, plan: &str, author: Author, topic: Topic, text: &str) -> u64 {
    let plan = h.app.post_plan_message(plan, &NewMessage::new(author, topic, text)).expect("post");
    plan.messages.last().expect("the message").id
}

#[test]
fn test_each_message_reaches_the_agent_with_the_conversation_it_belongs_to() {
    let h = harness();
    h.app.create_release("r", "R", "").expect("release");
    h.app.create_plan("p", "Payments", "").expect("create");
    h.app.apply_plan_ops("p", &task("a")).expect("a");
    let beside: Vec<PlanOp> = task("b").into_iter().filter(|op| !matches!(op, PlanOp::RemoveEdge { .. })).collect();
    h.app.apply_plan_ops("p", &beside).expect("b");
    h.app.apply_plan_ops("p", &[PlanOp::SetRelease { release: Some("r".into()) }]).expect("join");
    h.app.apply_plan_ops("p", &[PlanOp::Block { id: nid("a"), question: "which database?".into() }]).expect("ask");
    let other = say(&h, "p", Author::Agent, Topic::Step(nid("b")), "should [[step:b]] retry?");
    let answer = say(&h, "p", Author::User, Topic::Message(1), "postgres");
    let retry = say(&h, "p", Author::User, Topic::Message(other), "twice");
    let new = say(&h, "p", Author::User, Topic::General, "how far are you with `a`?");

    let inbox = h.app.unread_plan_messages("p").expect("inbox");
    assert_eq!(inbox.iter().map(|m| m.message.id).collect::<Vec<_>>(), [answer, retry, new]);
    let ids = |lines: &[cel_core::PlanMessage]| lines.iter().map(|m| m.id).collect::<Vec<_>>();
    let step = |at: usize| inbox[at].context.step.as_ref().map(|node| node.id.as_str().to_owned());
    assert_eq!((ids(&inbox[0].context.thread), step(0)), (vec![1], Some("a".into())));
    assert_eq!((ids(&inbox[1].context.thread), step(1)), (vec![other], Some("b".into())));
    assert!(matches!(&inbox[1].context.references[..], [Target::Step { step, .. }] if step == &nid("b")));
    assert_eq!((ids(&inbox[2].context.recent), step(2)), (vec![other, answer, retry], None), "a new conversation");
    assert!(matches!(&inbox[2].context.references[..], [Target::Step { step, .. }] if step == &nid("a")));
    assert!(inbox.iter().all(|m| m.context.plan_title == "Payments" && m.context.release.as_deref() == Some("r")));
}

#[test]
fn test_an_agent_cannot_refer_to_what_is_not_there() {
    let h = harness();
    h.app.create_plan("p", "P", "").expect("create");
    h.app.apply_plan_ops("p", &task("a")).expect("add");
    let post =
        |author: Author, text: &str| h.app.post_plan_message("p", &NewMessage::new(author, Topic::General, text));
    for text in ["[[step:ghost]]", "[[step:ghost/a]]", "[[plan:ghost]]", "[[release:ghost]]", "[[node:ghost]]"] {
        assert!(matches!(post(Author::Agent, text), Err(Error::UnknownReference(_))), "{text}");
        assert!(post(Author::User, text).is_ok(), "a person's text is never refused: {text}");
    }
    let block = |question: &str| PlanOp::Block { id: nid("a"), question: question.into() };
    assert!(matches!(h.app.apply_plan_ops("p", &[block("see [[plan:ghost]]")]), Err(Error::UnknownReference(_))));
    assert!(h.app.get_plan("p").expect("plan").blocked().is_empty(), "refused as a whole");
    h.app.apply_plan_ops("p", &[block("see [[plan:p]] and [[step:p/a]]")]).expect("ask");
    let line = h.app.get_plan("p").expect("plan").messages.last().expect("line").clone();
    assert!(line.asks && line.node == Some(nid("a")), "the question is part of the chat");
}

#[test]
fn test_the_page_learns_when_an_agent_starts_and_stops_listening() {
    let h = harness();
    h.app.create_plan("p", "P", "").expect("create");
    assert_eq!(h.app.agent_presence("p"), None);
    let mut events = h.app.subscribe();
    let scope = ChatScope::Plan("p".into());
    for waiting in [true, false] {
        h.app.agent_looked(&scope, waiting).expect("look");
        assert_eq!(h.app.agent_presence("p").map(|p| p.waiting), Some(waiting));
        assert!(events.try_recv().is_ok());
    }
    h.app.agent_looked(&scope, false).expect("look");
    assert!(events.try_recv().is_err(), "looking again at once is no news");
}

#[test]
fn test_a_finished_plan_takes_new_work_only_while_nothing_rests_on_it() {
    let h = nested();
    let finish = |id: &str| [set(id, PlanStatus::InProgress), set(id, PlanStatus::Done)];
    let after = |from: &str, id: &str| {
        vec![
            PlanOp::AddNode { id: nid(id), title: id.to_owned(), notes: String::new() },
            PlanOp::AddEdge { from: nid(from), to: nid(id) },
            PlanOp::AddEdge { from: nid(id), to: nid("complete") },
        ]
    };
    let complete = |name: &str| h.app.get_plan(name).expect("get").is_complete();
    h.app.create_release("r", "R", "").expect("release");
    h.app.apply_plan_ops("root", &[PlanOp::SetRelease { release: Some("r".into()) }]).expect("release");
    h.app.apply_plan_ops("kid", &task("k")).expect("add");
    h.app.apply_plan_ops("kid", &finish("k")).expect("finish");
    assert!(complete("kid"));
    h.app.apply_plan_ops("kid", &after("k", "more")).expect("nothing rests on it yet");
    assert!(!complete("kid"));
    h.app.apply_plan_ops("kid", &finish("more")).expect("finish");

    h.app.apply_plan_ops("root", &finish("a")).expect("the child is complete");
    let error = h.app.apply_plan_ops("kid", &after("more", "late")).expect_err("its step is done");
    assert!(matches!(error, Error::ChildPlanIncomplete { ref child, .. } if child == "kid"), "{error:?}");
    h.app.apply_plan_ops("root", &after("a", "b")).expect("the release is open");
    h.app.apply_plan_ops("root", &finish("b")).expect("finish");

    h.app.ship_release("r").expect("ship");
    let error = h.app.apply_plan_ops("root", &after("b", "late")).expect_err("shipped");
    assert!(matches!(error, Error::ReleaseShipped(ref r) if r == "r"), "{error:?}");
    assert!(complete("root") && complete("kid"));
}
