mod common;

use std::collections::BTreeSet;

use cel_core::{Kind, NodePatch, Op, STATECHART_KIND, State, StateKind, Statechart, Transition, Trigger};
use common::*;
use serde_json::{Value, json};

fn chart() -> Statechart {
    let state = |raw: &str, name: &str, transitions: Vec<Transition>| State {
        id: id(raw),
        name: name.to_owned(),
        kind: StateKind::Atomic,
        initial: None,
        entry: Vec::new(),
        exit: Vec::new(),
        transitions,
        states: Vec::new(),
    };
    let go = Transition {
        id: id("t-go"),
        trigger: Trigger::Event("go".to_owned()),
        target: Some(id("s-busy")),
        guard: None,
        actions: Vec::new(),
    };
    Statechart {
        root: State {
            kind: StateKind::Compound,
            initial: Some(id("s-idle")),
            states: vec![state("s-idle", "Idle", vec![go]), state("s-busy", "Busy", Vec::new())],
            ..state("s-root", "Root", Vec::new())
        },
    }
}

fn ops_json(ops: &[Op]) -> Value {
    json!({ "ops": ops.iter().map(|op| serde_json::to_value(op).expect("op json")).collect::<Vec<_>>() })
}

/// The ids of the node elements (`n-...`) in an SVG fragment.
fn node_ids(html: &str) -> BTreeSet<String> {
    html.split(r#"id="n-"#).skip(1).filter_map(|rest| rest.split('"').next()).map(|id| format!("n-{id}")).collect()
}

/// The layer toggle button for `name` in the page.
fn layer_button<'a>(page: &'a str, name: &str) -> Option<&'a str> {
    let label = format!("</span>{name} <small>");
    page.split("<button").skip(1).filter_map(|rest| rest.split("</button>").next()).find(|b| b.contains(&label))
}

fn set_of(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

#[tokio::test]
async fn test_stack_agent_edits_stream_conflicts_and_lifecycle() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_cel(dir.path(), &base_model(), None);
    let base = dir.path().to_str().expect("utf8");
    let served = start(config_from(&["--base", base])).await;
    let mut agent = Agent::connect(&served).await;

    // The agent drafts a layer: a node, an edge to `db`, a state machine and an edit of `api`.
    agent.ok("create_layer", json!({"name": "feature"})).await;
    let (cache, machine) = (new_id(&agent).await, new_id(&agent).await);
    let edge = new_id(&agent).await;
    let add_edge = cel_core::Edge {
        id: id(&edge),
        from: id(&cache),
        to: id("db"),
        kind: Kind::new("calls").expect("kind"),
        label: String::new(),
    };
    let rename_api = NodePatch { name: Some("api from feature".to_owned()), ..NodePatch::default() };
    let ops = [
        Op::AddNode { node: node(&cache, "service", None, &[]) },
        Op::AddEdge { edge: add_edge },
        Op::AddNode { node: node(&machine, STATECHART_KIND, None, &[]) },
        Op::SetMachine { node: id(&machine), chart: chart() },
        Op::UpdateNode { id: id("api"), patch: rename_api },
    ];
    agent.ok("apply_ops", ops_json(&ops)).await;
    let diff = agent.ok("diff", json!({})).await;
    for reference in [format!("node:{cache}"), format!("edge:{edge}"), format!("machine:{machine}"), "node:api".into()]
    {
        assert!(diff.contains(&reference), "{reference} missing from the layer diff: {diff}");
    }

    // A stream snapshots the layer, then patches after a change. A rename widens a box and so
    // re-lays out the diagram: the patch may move other nodes, but never adds or drops one.
    let mut feature_view = SseReader::open(&served, json!({"layers": ["feature"], "focus": ""})).await;
    let edges = feature_view.until(r#"<g id="edges">"#).await;
    assert!(edges.contains(&format!(r#"id="e-{edge}""#)), "{edges}");
    let nodes = feature_view.until(r#"<g id="nodes">"#).await;
    assert!(nodes.contains("event: datastar-patch-elements") && nodes.contains("data: namespace svg"), "{nodes}");
    assert!(class_of(&nodes, &format!("n-{cache}")).contains(&"status-added"), "{nodes}");
    assert!(class_of(&nodes, &format!("n-{machine}")).contains(&"status-added"), "{nodes}");

    let rename = NodePatch { name: Some("renamed cache".to_owned()), ..NodePatch::default() };
    agent.ok("apply_ops", ops_json(&[Op::UpdateNode { id: id(&cache), patch: rename }])).await;
    // The sidebar frame carries the new name too, so wait for the drawn label itself.
    let patch = feature_view.until(">renamed cache</text>").await;
    assert!(patch.contains("event: datastar-patch-elements") && patch.contains("data: namespace svg"), "{patch}");
    assert!(patch.contains(&format!(r#"id="n-{cache}""#)), "{patch}");
    assert!(
        !patch.contains("data: mode append") && !patch.contains("data: mode remove"),
        "an update morphs in place: {patch}"
    );
    let (before, after) = (node_ids(&nodes), node_ids(&patch));
    assert!(after.contains(&format!("n-{cache}")) && after.is_subset(&before), "{before:?} vs {after:?}");

    // A second agent session drafts `other`, which edits the same node; toggling both layers on
    // reports the conflict.
    let other_agent = Agent::connect(&served).await;
    other_agent.ok("create_layer", json!({"name": "other"})).await;
    let rename_api = NodePatch { name: Some("api from other".to_owned()), ..NodePatch::default() };
    other_agent.ok("apply_ops", ops_json(&[Op::UpdateNode { id: id("api"), patch: rename_api }])).await;
    let mut both_view = SseReader::open(&served, json!({"layers": ["feature", "other"], "focus": ""})).await;
    let nodes = both_view.until(r#"<g id="nodes">"#).await;
    let api_class = class_of(&nodes, "n-api");
    assert!(api_class.contains(&"conflict") && api_class.contains(&"status-modified"), "{api_class:?}");
    assert!(!class_of(&nodes, &format!("n-{cache}")).contains(&"conflict"), "{nodes}");
    let diagram = agent.ok_json("diagram", json!({"layers": ["feature", "other"]})).await;
    let conflicts: Vec<&str> =
        diagram["conflicts"].as_array().expect("conflicts").iter().filter_map(Value::as_str).collect();
    assert_eq!(conflicts, ["node:api"], "{diagram}");
    let conflict_free = agent.ok_json("diagram", json!({"layers": ["feature"]})).await;
    assert!(conflict_free["conflicts"].as_array().expect("conflicts").is_empty(), "{conflict_free}");

    // The lifecycle, one table row per step. An accepted step moves the layer to the expected
    // state; a refused one leaves state and offered tools as they were.
    let editing = agent.tool_names().await;
    assert!(editing.contains("apply_ops") && editing.contains("generate_spec"), "{editing:?}");
    assert_eq!(agent.lifecycle_tools().await, set_of(&["propose", "abandon"]));

    enum Step {
        Takes { tool: &'static str, state: &'static str, offered: &'static [&'static str] },
        Refused { tool: &'static str, code: &'static str },
        Spec,
    }
    let steps = [
        Step::Takes { tool: "propose", state: "proposed", offered: &["reject", "abandon"] },
        Step::Refused { tool: "approve", code: "guard_failed" },
        Step::Spec,
        Step::Takes { tool: "approve", state: "approved", offered: &["start", "abandon"] },
        Step::Takes { tool: "start", state: "implementing", offered: &["request_review", "abandon"] },
        Step::Takes { tool: "request_review", state: "in_review", offered: &["changes_requested", "abandon"] },
        Step::Refused { tool: "merge", code: "guard_failed" },
    ];
    for step in steps {
        match step {
            Step::Takes { tool, state, offered } => {
                // Drop notifications from earlier steps so the next one is this step's.
                while agent.list_changes.try_recv().is_ok() {}
                agent.ok(tool, json!({})).await;
                assert_eq!(agent.layer_state("feature").await, state, "after {tool}");
                assert_eq!(agent.lifecycle_tools().await, set_of(offered), "after {tool}");
                tokio::time::timeout(WAIT, agent.list_changes.recv())
                    .await
                    .unwrap_or_else(|_| panic!("no tools/list_changed after {tool}"))
                    .expect("notification channel open");
            }
            Step::Refused { tool, code } => {
                let (state, tools) = (agent.layer_state("feature").await, agent.tool_names().await);
                assert_eq!(agent.error_code(tool).await, code, "{tool}");
                assert_eq!(agent.layer_state("feature").await, state, "{tool} must not move the layer");
                assert_eq!(agent.tool_names().await, tools, "{tool} must not change the tools");
            }
            Step::Spec => {
                let spec = agent.ok("generate_spec", json!({})).await;
                assert!(spec.contains(&format!("node `{cache}`")), "{spec}");
                assert!(spec.contains(&format!("machine on node `{machine}`")), "{spec}");
                assert!(spec.contains("Idle") && spec.contains("Busy") && spec.contains("go"), "{spec}");
                assert_eq!(agent.lifecycle_tools().await, set_of(&["reject", "approve", "abandon"]));
            }
        }
    }
    assert_eq!(agent.error_code_with("apply_ops", json!({"ops": []})).await, "layer_not_editable", "a layer in review");

    agent.close().await;
    other_agent.close().await;
    served.stop(vec![feature_view, both_view]).await;
}
#[tokio::test]
async fn test_stack_serves_git_revisions_with_change_styling() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    git(repo, &["init", "--quiet", "-b", "main"]);
    write_cel(repo, &base_model(), None);
    git(repo, &["add", "."]);
    git(repo, &["commit", "--quiet", "-m", "base"]);
    git(repo, &["tag", "rev1"]);

    let mut next = base_model();
    let renamed = NodePatch { name: Some("api renamed".to_owned()), ..NodePatch::default() };
    next.nodes.insert(id("api"), next.nodes[&id("api")].patched(&renamed));
    next.nodes.insert(id("ledger"), node("ledger", "service", None, &["area:Billing Core"]));
    write_cel(repo, &next, None);
    git(repo, &["add", "."]);
    git(repo, &["commit", "--quiet", "-m", "release"]);
    git(repo, &["tag", "rev2"]);

    let repo = repo.to_str().expect("utf8");
    let (base, layer) = (format!("{repo}@rev1"), format!("rel={repo}@rev2"));
    let served = start(config_from(&["--base", &base, "--layer", &layer])).await;

    let page = tokio::time::timeout(WAIT, reqwest::get(served.url("/"))).await.expect("page in time").expect("page");
    let page = page.text().await.expect("text");
    let button = layer_button(&page, "rel").unwrap_or_else(|| panic!("no toggle button for rel: {page}"));
    assert!(button.contains("2 changes"), "{button}");

    let mut view = SseReader::open(&served, json!({"layers": ["rel"], "focus": ""})).await;
    let nodes = view.until(r#"<g id="nodes">"#).await;
    let ledger = class_of(&nodes, "n-ledger");
    assert!(ledger.contains(&"status-added") && ledger.contains(&"area-billing-core"), "{ledger:?}");
    let api = class_of(&nodes, "n-api");
    assert!(api.contains(&"status-modified") && api.contains(&"area-core"), "{api:?}");
    let db = class_of(&nodes, "n-db");
    assert!(db.contains(&"status-unchanged") && !db.iter().any(|c| c.starts_with("area-")), "{db:?}");

    served.stop(vec![view]).await;
}
