mod common;

use std::collections::BTreeSet;
use std::sync::Arc;

use cel_app::{
    Anchor, AnnotationKind, AnnotationSeverity, AnnotationStatus, App, AppChange, AppConfig, ChangeStatus, Error,
    FactSource, InMemoryLayerStore, LayerListing, LayerOrigin, LayerRecord, LayerSeed, LayerStore, ModelSource,
    NarrationField, NeverMerged, NewAnnotation, Pruned, SearchField,
};
use cel_core::{LifecycleEvent as E, LifecycleState as S, Op, Ref};
use common::*;

fn add_node_op(raw: &str) -> Op {
    Op::AddNode { node: node(raw, "service", None, &[]) }
}

fn set_state(h: &Harness, name: &str, state: S) {
    let record = h.store.get(name).expect("get").expect("exists");
    h.store.put(LayerRecord { state, ..record }).expect("put");
}

#[test]
fn test_apply_ops_gated_by_lifecycle_state() {
    let cases = [
        (S::Drafting, true),
        (S::Proposed, false),
        (S::Approved, false),
        (S::Implementing, true),
        (S::InReview, false),
        (S::Merged, false),
        (S::Abandoned, false),
    ];
    for (state, editable) in cases {
        let h = harness();
        h.app.create_layer("feat/x").expect("create");
        set_state(&h, "feat/x", state);
        let result = h.app.apply_ops("feat/x", &[add_node_op("n1")]);
        match (editable, result) {
            (true, Ok(applied)) => assert_eq!(applied.touched, BTreeSet::from([Ref::Node(id("n1"))]), "{state}"),
            (false, Err(Error::LayerNotEditable { state: got, .. })) => assert_eq!(got, state),
            (_, other) => panic!("{state}: unexpected {other:?}"),
        }
        assert_eq!(h.app.is_editable("feat/x").expect("editable"), editable, "{state}");
        let info = h.app.layer("feat/x").expect("layer");
        assert_eq!((info.editable, info.terminal), (editable, state.is_terminal()), "{state}");
        let raw = h.app.apply_raw_ops("feat/x", &[serde_json::json!({"op": "remove_edge", "id": "e1"})]);
        assert_eq!(raw.is_ok(), editable, "raw ops in {state}");
    }
}

#[test]
fn test_apply_ops_rejected_batch_changes_nothing() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    let err = h.app.apply_ops("l", &[add_node_op("n1"), Op::RemoveNode { id: id("ghost") }]).expect_err("rejected");
    assert!(matches!(err, Error::Apply(ref e) if e.index == 1), "{err:?}");
    assert!(h.app.diff("l").expect("diff").is_empty());
    let err = h.app.apply_raw_ops("l", &[serde_json::json!({"op": "nope"})]).expect_err("malformed");
    assert!(matches!(err, Error::Apply(ref e) if e.index == 0), "{err:?}");
}

#[test]
fn test_apply_ops_unknown_layer_is_an_error() {
    let h = harness();
    assert!(matches!(h.app.apply_ops("nope", &[]), Err(Error::UnknownLayer(name)) if name == "nope"));
}

#[test]
fn test_transition_approve_needs_generated_spec() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    assert_eq!(h.app.valid_events("l").expect("events"), [E::Propose, E::Abandon]);
    assert_eq!(h.app.transition("l", E::Propose).expect("propose"), S::Proposed);

    let err = h.app.transition("l", E::Approve).expect_err("blocked");
    assert!(matches!(err, Error::Core(cel_core::Error::GuardFailed { guard: cel_core::Guard::HasSpec, .. })));
    assert_eq!(h.app.layer("l").expect("layer").state, S::Proposed);

    h.app.generate_spec("l").expect("spec");
    assert!(h.app.layer("l").expect("layer").has_spec);
    assert_eq!(h.app.transition("l", E::Approve).expect("approve"), S::Approved);
}

#[test]
fn test_transition_merge_follows_fact_source() {
    for (merged_into_main, expected) in [(false, false), (true, true)] {
        let h = harness_with(Arc::new(FixedFacts(merged_into_main)));
        h.app.load_read_only_layer("l", &base_model(), &LayerSeed::default()).expect("branch layer");
        set_state(&h, "l", S::InReview);
        assert_eq!(h.app.valid_events("l").expect("events").contains(&E::Merge), expected);
        assert_eq!(h.app.transition("l", E::Merge).is_ok(), expected);
    }
}

fn linked(codebase: &str, merged: bool) -> cel_app::LinkedBranch {
    cel_app::LinkedBranch { codebase: codebase.into(), branch: "feat".into(), commit: "a".repeat(40), merged }
}

#[test]
fn test_transition_merge_waits_for_every_linked_branch() {
    let h = harness_with(Arc::new(FixedFacts(true)));
    h.app.load_read_only_layer("l", &base_model(), &LayerSeed::default()).expect("branch layer");
    set_state(&h, "l", S::InReview);
    h.app.link_branch("l", linked("api", true)).expect("link");
    h.app.link_branch("l", linked("web", false)).expect("link");
    assert!(!h.app.valid_events("l").expect("events").contains(&E::Merge));
    h.app.link_branch("l", linked("web", true)).expect("seen again");
    assert_eq!(h.app.transition("l", E::Merge).expect("merge"), S::Merged);
    assert!(matches!(h.app.unlink_branch("l", "web", "feat"), Err(Error::LayerTerminal { .. })));
}

#[test]
fn test_linked_branches_leave_the_rest_of_the_layer_alone() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.app.generate_spec("l").expect("spec");
    let before = h.app.layer("l").expect("layer");
    h.app.link_branch("l", linked("web", false)).expect("link");
    let info = h.app.link_branch("l", linked("api", false)).expect("link");
    assert_eq!(info.branches, [linked("api", false), linked("web", false)]);
    assert_eq!((info.has_spec, info.updated_at), (true, before.updated_at));
    let version = info.version;
    assert_eq!(h.app.link_branch("l", linked("api", false)).expect("again").version, version, "nothing to write");
    assert_eq!(h.app.unlink_branch("l", "api", "feat").expect("unlink").branches, [linked("web", false)]);
    assert!(matches!(h.app.unlink_branch("l", "api", "feat"), Err(Error::BranchNotLinked { .. })));
}

#[test]
fn test_transition_merge_never_holds_for_a_draft() {
    let h = harness_with(Arc::new(FixedFacts(true)));
    h.app.create_layer("l").expect("create");
    h.app.link_branch("l", linked("api", true)).expect("its code is merged, its changes are not in the model");
    set_state(&h, "l", S::InReview);
    assert!(!h.app.valid_events("l").expect("events").contains(&E::Merge));
    let err = h.app.transition("l", E::Merge).expect_err("a draft has no branch to merge");
    let guard = cel_core::Guard::HeadIsAncestorOfMain;
    assert!(matches!(err, Error::Core(cel_core::Error::GuardFailed { guard: g, .. }) if g == guard), "{err:?}");
}

#[test]
fn test_store_put_stale_version_is_rejected() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    let first = h.store.get("l").expect("get").expect("exists");
    let second = h.store.put(first.clone()).expect("fresh write");
    assert_eq!(second.version, first.version + 1);
    let err = h.store.put(first).expect_err("stale");
    assert!(matches!(err, Error::StaleVersion { expected: 1, actual: 2, .. }), "{err:?}");
}

#[test]
fn test_store_put_version_rules() {
    let store = InMemoryLayerStore::new();
    let record = |name: &str, version| LayerRecord {
        name: name.to_owned(),
        state: S::Drafting,
        changes: Default::default(),
        spec: None,
        spec_base: None,
        origin: LayerOrigin::Draft,
        created_at: 0,
        updated_at: 0,
        narration: Default::default(),
        branches: Vec::new(),
        pushed: None,
        version,
    };
    store.put(record("a", 0)).expect("new");
    assert!(matches!(store.put(record("a", 0)), Err(Error::LayerExists(_))));
    assert!(matches!(store.put(record("b", 3)), Err(Error::UnknownLayer(_))));
    assert!(matches!(store.put(record("bad name", 0)), Err(Error::InvalidLayerName { .. })));
    let names: Vec<_> = store.list().expect("list").records.into_iter().map(|r| r.name).collect();
    assert_eq!(names, ["a"]);
}

#[test]
fn test_validate_layer_name_table() {
    let cases = [
        ("feat/auth-rework", true),
        ("v1.2", true),
        ("", false),
        ("/lead", false),
        ("trail/", false),
        ("a//b", false),
        ("a..b", false),
        (".hidden", false),
        ("a/.b", false),
        ("-dash", false),
        ("has space", false),
        ("a.lock", false),
        ("a.lock/b", false),
        ("a/b.lock/c", false),
        ("HEAD", true),
        ("HEADER", true),
        ("head", true),
        ("a/b.locked", true),
        ("ends.", false),
        ("semi;colon", false),
        ("ünï", false),
    ];
    for (name, ok) in cases {
        assert_eq!(cel_app::validate_layer_name(name).is_ok(), ok, "{name:?}");
    }
}

#[test]
fn test_create_layer_duplicate_and_bad_name() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    assert!(matches!(h.app.create_layer("l"), Err(Error::LayerExists(_))));
    assert!(matches!(h.app.create_layer("../x"), Err(Error::InvalidLayerName { .. })));
}

fn narration_config(change: impl FnOnce(&mut cel_app::NarrationLimits)) -> AppConfig {
    let mut config = AppConfig::default();
    change(&mut config.narration);
    config
}

#[test]
fn test_new_rejects_invalid_config() {
    let cases = [
        AppConfig { event_capacity: 0, ..AppConfig::default() },
        AppConfig { search_limit: 0, ..AppConfig::default() },
        AppConfig { git_timeout: std::time::Duration::ZERO, ..AppConfig::default() },
        narration_config(|l| l.max_description_bytes = 0),
        narration_config(|l| l.max_annotation_bytes = 0),
        narration_config(|l| l.max_annotations_per_layer = 0),
        narration_config(|l| l.max_author_chars = 0),
    ];
    for config in cases {
        let result = App::new(
            Arc::new(InMemoryLayerStore::new()),
            Arc::new(NeverMerged),
            FakeClock::default(),
            CountingEntropy(0),
            config,
        );
        assert!(matches!(result, Err(Error::InvalidConfig(_))));
    }
}

#[test]
fn test_set_base_rejects_inconsistent_model() {
    let h = harness();
    let mut broken = base_model();
    broken.edges.insert(id("bad"), edge("bad", "api", "missing"));
    assert!(matches!(h.app.set_base(broken), Err(Error::Core(cel_core::Error::InvalidModel(_)))));
    assert_eq!(h.app.base(), base_model());
}

#[test]
fn test_diagram_top_level_rolls_up_edges_and_reads_areas() {
    let h = harness();
    let diagram = h.app.diagram(None, &[]).expect("diagram");
    let ids: Vec<_> = diagram.nodes.iter().map(|n| n.node.id.as_str()).collect();
    assert_eq!(ids, ["api", "db", "flow"]);
    let api = &diagram.nodes[0];
    assert_eq!((api.area.as_deref(), api.child_count), (Some("core"), 1));
    assert_eq!(diagram.nodes[1].area, None, "no area tag");
    assert!(diagram.nodes.iter().all(|n| n.status == ChangeStatus::Unchanged));
    let edges: Vec<_> = diagram.edges.iter().map(|e| (e.edge.id.as_str(), e.from.as_str(), e.to.as_str())).collect();
    assert_eq!(edges, [("e1", "api", "db"), ("e2", "api", "db")], "handler->db rolls up to api->db");
}

#[test]
fn test_diagram_focus_shows_children_only() {
    let h = harness();
    let diagram = h.app.diagram(Some(&id("api")), &[]).expect("diagram");
    let ids: Vec<_> = diagram.nodes.iter().map(|n| n.node.id.as_str()).collect();
    assert_eq!(ids, ["handler"]);
    assert!(diagram.edges.is_empty(), "handler->db leaves the focus, api->db is not inside it");
    assert!(matches!(h.app.diagram(Some(&id("ghost")), &[]), Err(Error::Core(cel_core::Error::UnknownNode(_)))));
}

#[test]
fn test_diagram_marks_added_modified_and_removed_but_keeps_removed_visible() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.app
        .apply_ops(
            "l",
            &[
                add_node_op("cache"),
                Op::UpdateNode {
                    id: id("db"),
                    patch: cel_core::NodePatch { name: Some("renamed".into()), ..Default::default() },
                },
                Op::RemoveEdge { id: id("e1") },
            ],
        )
        .expect("ops");
    let diagram = h.app.diagram(None, &["l".to_owned()]).expect("diagram");
    let status = |raw: &str| diagram.nodes.iter().find(|n| n.node.id.as_str() == raw).map(|n| n.status);
    assert_eq!(status("cache"), Some(ChangeStatus::Added));
    assert_eq!(status("db"), Some(ChangeStatus::Modified));
    assert_eq!(status("api"), Some(ChangeStatus::Unchanged));
    let e1 = diagram.edges.iter().find(|e| e.edge.id.as_str() == "e1").expect("removed edge still drawn");
    assert_eq!((e1.status, e1.layers.as_slice()), (ChangeStatus::Removed, ["l".to_owned()].as_slice()));
    let db = diagram.nodes.iter().find(|n| n.node.id.as_str() == "db").expect("db");
    assert_eq!(db.layers, ["l"]);
}

#[test]
fn test_diagram_removed_node_stays_visible() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.app
        .apply_ops(
            "l",
            &[Op::RemoveEdge { id: id("e1") }, Op::RemoveEdge { id: id("e2") }, Op::RemoveNode { id: id("db") }],
        )
        .expect("ops");
    let diagram = h.app.diagram(None, &["l".to_owned()]).expect("diagram");
    let db = diagram.nodes.iter().find(|n| n.node.id.as_str() == "db").expect("removed node visible");
    assert_eq!(db.status, ChangeStatus::Removed);
    assert_eq!(diagram.edges.len(), 2, "removed edges between visible nodes stay too");
    assert!(diagram.issues.is_empty());
}

#[test]
fn test_diagram_reports_conflicts_and_last_layer_wins() {
    let h = harness();
    for (layer, name) in [("a", "from a"), ("b", "from b")] {
        h.app.create_layer(layer).expect("create");
        let patch = cel_core::NodePatch { name: Some(name.into()), ..Default::default() };
        h.app.apply_ops(layer, &[Op::UpdateNode { id: id("db"), patch }]).expect("ops");
    }
    let diagram = h.app.diagram(None, &["a".to_owned(), "b".to_owned()]).expect("diagram");
    assert_eq!(diagram.conflicts, [Ref::Node(id("db"))]);
    let db = diagram.nodes.iter().find(|n| n.node.id.as_str() == "db").expect("db");
    assert_eq!((db.node.name.as_str(), db.layers.as_slice()), ("from b", ["a".to_owned(), "b".to_owned()].as_slice()));
    let reversed = h.app.diagram(None, &["b".to_owned(), "a".to_owned()]).expect("diagram");
    assert_eq!(reversed.conflicts, diagram.conflicts);
    assert_eq!(reversed.nodes[1].node.name, "from a");
}

#[test]
fn test_diagram_rejects_unknown_and_duplicate_layers() {
    let h = harness();
    h.app.create_layer("a").expect("create");
    assert!(matches!(h.app.diagram(None, &["zzz".to_owned()]), Err(Error::UnknownLayer(_))));
    assert!(matches!(h.app.diagram(None, &["a".to_owned(), "a".to_owned()]), Err(Error::DuplicateLayer(_))));
}

#[test]
fn test_diagram_reports_semantic_issues_from_disjoint_layers() {
    let h = harness();
    for layer in ["rm", "wire"] {
        h.app.create_layer(layer).expect("create");
    }
    h.app
        .apply_ops(
            "rm",
            &[Op::RemoveEdge { id: id("e1") }, Op::RemoveEdge { id: id("e2") }, Op::RemoveNode { id: id("db") }],
        )
        .expect("ops");
    h.app.apply_ops("wire", &[Op::AddEdge { edge: edge("e3", "api", "db") }]).expect("ops");
    let diagram = h.app.diagram(None, &["rm".to_owned(), "wire".to_owned()]).expect("diagram");
    assert!(!diagram.issues.is_empty(), "e3 dangles once db is removed");
}

#[test]
fn test_diagram_layer_follows_a_new_base() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.app.apply_ops("l", &[add_node_op("cache")]).expect("ops");
    let mut next = base_model();
    let extra = node("queue", "service", None, &[]);
    next.nodes.insert(extra.id.clone(), extra);
    h.app.set_base(next).expect("base");
    let diagram = h.app.diagram(None, &["l".to_owned()]).expect("diagram");
    let ids: Vec<_> = diagram.nodes.iter().map(|n| n.node.id.as_str()).collect();
    assert_eq!(ids, ["api", "cache", "db", "flow", "queue"]);
}

#[test]
fn test_search_matches_fields_case_insensitively_and_limits() {
    let h = harness();
    let cases = [
        ("API", vec![("api", SearchField::Id)]),
        ("HANDLER NAME", vec![("handler", SearchField::Name)]),
        ("store", vec![("db", SearchField::Kind)]),
        ("persist", vec![("db", SearchField::Tag)]),
        ("zzz", vec![]),
    ];
    for (query, want) in cases {
        let got: Vec<_> =
            h.app.search(query, &[]).expect("search").into_iter().map(|hit| (hit.id, hit.matched)).collect();
        let want: Vec<_> = want.into_iter().map(|(i, f)| (id(i), f)).collect();
        assert_eq!(got, want, "{query}");
    }
    assert!(matches!(h.app.search("  ", &[]), Err(Error::EmptyQuery)));

    let limited = App::new(
        Arc::new(InMemoryLayerStore::new()),
        Arc::new(NeverMerged),
        FakeClock::default(),
        CountingEntropy(0),
        AppConfig { search_limit: 2, ..AppConfig::default() },
    )
    .expect("app");
    limited.set_base(base_model()).expect("base");
    assert_eq!(limited.search("name", &[]).expect("search").len(), 2);
}

#[test]
fn test_search_sees_layer_nodes() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.app.apply_ops("l", &[add_node_op("cache")]).expect("ops");
    assert!(h.app.search("cache", &[]).expect("search").is_empty());
    assert_eq!(h.app.search("cache", &["l".to_owned()]).expect("search").len(), 1);
}

#[test]
fn test_generate_spec_lists_changes_and_machine_skeleton() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.app
        .apply_ops(
            "l",
            &[
                add_node_op("cache"),
                Op::RemoveEdge { id: id("e1") },
                Op::SetMachine { node: id("flow"), chart: flow_chart(&["idle", "busy", "failed"]) },
            ],
        )
        .expect("ops");
    let spec = h.app.generate_spec("l").expect("spec");
    for needle in [
        "# Layer spec: l",
        "- [ ] added node `cache` (`service`)",
        "- [ ] removed edge `e1`: `api` -> `db` (`calls`)",
        "- [ ] modified machine on node `flow`",
        "Implementation spec: flow",
        "Added states",
        "`failed`",
    ] {
        assert!(spec.contains(needle), "missing {needle:?} in:\n{spec}");
    }
    assert_eq!(h.app.spec("l").expect("spec"), Some(spec.clone()));
    assert_eq!(h.app.generate_spec("l").expect("again"), spec, "deterministic");
}

#[test]
fn test_generate_spec_added_machine_reads_as_additions() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.app
        .apply_ops(
            "l",
            &[
                Op::AddNode { node: node("flow2", "statechart", None, &[]) },
                Op::SetMachine { node: id("flow2"), chart: flow_chart(&["idle", "busy"]) },
            ],
        )
        .expect("ops");
    let spec = h.app.generate_spec("l").expect("spec");
    assert!(spec.contains("- [ ] added machine on node `flow2`"));
    assert!(spec.contains("`busy`") && spec.contains("`idle`"), "{spec}");
}

#[test]
fn test_generate_spec_terminal_layer_is_refused() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    set_state(&h, "l", S::Merged);
    assert!(matches!(h.app.generate_spec("l"), Err(Error::LayerTerminal { state: S::Merged, .. })));
}

#[test]
fn test_subscribe_receives_every_mutation_with_touched_refs() {
    let h = harness();
    let mut rx = h.app.subscribe();
    h.app.set_base(base_model()).expect("base");
    h.app.create_layer("l").expect("create");
    h.app.apply_ops("l", &[add_node_op("cache"), Op::RemoveEdge { id: id("e1") }]).expect("ops");
    h.app.generate_spec("l").expect("spec");
    h.app.transition("l", E::Propose).expect("propose");

    let mut got = Vec::new();
    while let Ok(event) = rx.try_recv() {
        got.push((event.layer, event.change));
    }
    let touched = BTreeSet::from([Ref::Node(id("cache")), Ref::Edge(id("e1"))]);
    assert_eq!(
        got,
        [
            (None, AppChange::BaseSet),
            (Some("l".to_owned()), AppChange::LayerCreated),
            (Some("l".to_owned()), AppChange::OpsApplied { touched }),
            (Some("l".to_owned()), AppChange::SpecGenerated),
            (Some("l".to_owned()), AppChange::Transitioned { from: S::Drafting, event: E::Propose, to: S::Proposed }),
        ]
    );
}

#[test]
fn test_subscribe_failed_mutation_emits_nothing() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    let mut rx = h.app.subscribe();
    h.app.apply_ops("l", &[Op::RemoveNode { id: id("ghost") }]).expect_err("rejected");
    h.app.transition("l", E::Approve).expect_err("invalid");
    assert!(rx.try_recv().is_err());
}

#[test]
fn test_apply_ops_noop_batch_keeps_version_and_emits_nothing() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    let mut rx = h.app.subscribe();
    let applied = h.app.apply_ops("l", &[]).expect("noop");
    assert!(applied.touched.is_empty());
    assert_eq!(applied.layer.version, 1);
    assert!(rx.try_recv().is_err());
}

#[test]
fn test_next_id_is_increasing_and_clock_stamps_records() {
    let h = harness();
    let (a, b) = (h.app.next_id().expect("id"), h.app.next_id().expect("id"));
    assert!(a < b);
    let created = h.app.create_layer("l").expect("create");
    h.clock.set(5_000);
    let edited = h.app.apply_ops("l", &[add_node_op("n")]).expect("ops").layer;
    assert_eq!((created.created_at, edited.created_at, edited.updated_at), (1_000, 1_000, 5_000));
    assert_eq!(edited.change_count, 1);
}

#[test]
fn test_spec_goes_stale_after_an_edit() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.app.generate_spec("l").expect("spec");
    h.app.transition("l", E::Propose).expect("propose");
    assert!(h.app.layer("l").expect("layer").has_spec);

    set_state(&h, "l", S::Drafting);
    h.app.apply_ops("l", &[add_node_op("late")]).expect("edit");
    assert!(!h.app.layer("l").expect("layer").has_spec);
    assert_eq!(h.app.spec("l").expect("spec"), None);

    h.app.transition("l", E::Propose).expect("propose");
    assert!(matches!(
        h.app.transition("l", E::Approve),
        Err(Error::Core(cel_core::Error::GuardFailed { guard: cel_core::Guard::HasSpec, .. }))
    ));
    h.app.generate_spec("l").expect("regenerate");
    assert_eq!(h.app.transition("l", E::Approve).expect("approve"), S::Approved);
}

#[test]
fn test_spec_goes_stale_when_the_base_changes() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.app.apply_ops("l", &[add_node_op("n")]).expect("edit");
    let spec = h.app.generate_spec("l").expect("spec");
    assert_eq!(h.app.spec("l").expect("spec"), Some(spec));

    h.app.set_base(base_model()).expect("same content, same identity");
    assert!(h.app.layer("l").expect("layer").has_spec, "an identical base keeps the spec fresh");

    let mut changed = base_model();
    changed.nodes.insert(id("extra"), node("extra", "service", None, &[]));
    h.app.set_base(changed).expect("different content");
    assert!(!h.app.layer("l").expect("layer").has_spec);
    assert_eq!(h.app.spec("l").expect("spec"), None);
    assert!(!h.app.layers().expect("layers")[0].has_spec);

    h.app.generate_spec("l").expect("regenerate");
    assert!(h.app.layer("l").expect("layer").has_spec);
}

#[test]
fn test_events_carry_the_layer_version() {
    let h = harness();
    let mut rx = h.app.subscribe();
    h.app.set_base(base_model()).expect("base");
    h.app.create_layer("l").expect("create");
    h.app.apply_ops("l", &[add_node_op("n")]).expect("ops");
    let versions: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).map(|e| e.version).collect();
    assert_eq!(versions, [None, Some(1), Some(2)]);
}

#[test]
fn test_apply_ops_concurrent_writers_each_win_or_lose_cleanly() {
    const WRITERS: usize = 8;
    let h = harness();
    h.app.create_layer("l").expect("create");
    let mut rx = h.app.subscribe();
    let barrier = std::sync::Barrier::new(WRITERS);

    let outcomes: Vec<Result<cel_app::Applied, Error>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..WRITERS)
            .map(|n| {
                let (app, barrier) = (&h.app, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    app.apply_ops("l", &[add_node_op(&format!("n{n}"))])
                })
            })
            .collect();
        handles.into_iter().map(|handle| handle.join().expect("thread")).collect()
    });

    let winners: Vec<_> = outcomes.iter().filter_map(|o| o.as_ref().ok()).collect();
    assert!(!winners.is_empty());
    for loser in outcomes.iter().filter_map(|o| o.as_ref().err()) {
        assert!(matches!(loser, Error::StaleVersion { .. }), "{loser:?}");
    }
    let versions: BTreeSet<u64> = winners.iter().map(|w| w.layer.version).collect();
    assert_eq!(versions.len(), winners.len(), "one winner per version");
    let events = std::iter::from_fn(|| rx.try_recv().ok()).count();
    assert_eq!(events, winners.len(), "one event per success");
    let stored = h.app.diff("l").expect("diff");
    assert_eq!(stored.len(), winners.len(), "every winner's node is in the layer, no loser's");
}

/// A store whose writes fail on demand, to prove a failed write is announced to nobody.
struct FlakyStore {
    inner: InMemoryLayerStore,
    failing: std::sync::atomic::AtomicBool,
}

impl LayerStore for FlakyStore {
    fn get(&self, name: &str) -> Result<Option<LayerRecord>, Error> {
        self.inner.get(name)
    }

    fn list(&self) -> Result<LayerListing, Error> {
        self.inner.list()
    }

    fn put(&self, record: LayerRecord) -> Result<LayerRecord, Error> {
        if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(Error::Store("disk on fire".into()));
        }
        self.inner.put(record)
    }

    fn remove(&self, name: &str) -> Result<LayerRecord, Error> {
        self.inner.remove(name)
    }

    fn remove_seen(&self, seen: &LayerRecord) -> Result<LayerRecord, Error> {
        self.inner.remove_seen(seen)
    }

    fn remove_branch(&self, name: &str) -> Result<LayerRecord, Error> {
        self.inner.remove_branch(name)
    }

    fn branch_layers(&self) -> Result<std::collections::BTreeSet<String>, Error> {
        self.inner.branch_layers()
    }

    fn prune_orphans(&self, keep: &std::collections::BTreeSet<String>) -> Result<Pruned, Error> {
        self.inner.prune_orphans(keep)
    }

    fn seed_from_remote(&self, source: &str) -> Result<Option<LayerRecord>, Error> {
        self.inner.seed_from_remote(source)
    }
}

#[test]
fn test_failing_store_emits_nothing_and_keeps_state() {
    let store = Arc::new(FlakyStore { inner: InMemoryLayerStore::new(), failing: false.into() });
    let shared: Arc<dyn LayerStore> = store.clone();
    let app = App::new(shared, Arc::new(NeverMerged), FakeClock::default(), CountingEntropy(0), AppConfig::default())
        .expect("app");
    app.set_base(base_model()).expect("base");
    app.create_layer("l").expect("create");
    let mut rx = app.subscribe();

    store.failing.store(true, std::sync::atomic::Ordering::SeqCst);
    let failures = [
        app.create_layer("other").map(drop),
        app.apply_ops("l", &[add_node_op("n")]).map(drop),
        app.transition("l", E::Propose).map(drop),
        app.generate_spec("l").map(drop),
    ];
    for failure in failures {
        assert!(matches!(failure, Err(Error::Store(_))), "{failure:?}");
    }
    assert!(rx.try_recv().is_err(), "no event for a write that did not happen");

    store.failing.store(false, std::sync::atomic::Ordering::SeqCst);
    let layer = app.layer("l").expect("layer");
    assert_eq!((layer.state, layer.change_count, layer.has_spec), (S::Drafting, 0, false));
}

struct BrokenFacts;

impl FactSource for BrokenFacts {
    fn head_is_ancestor_of_main(&self, _layer: &str) -> Result<bool, Error> {
        Err(Error::Facts("git is gone".into()))
    }
}

#[test]
fn test_fact_source_failure_blocks_transitions_without_events() {
    let h = harness_with(Arc::new(BrokenFacts));
    h.app.load_read_only_layer("l", &base_model(), &LayerSeed::default()).expect("branch layer");
    let mut rx = h.app.subscribe();
    assert!(matches!(h.app.transition("l", E::Propose), Err(Error::Facts(_))));
    assert!(matches!(h.app.valid_events("l"), Err(Error::Facts(_))));
    assert_eq!(h.app.layer("l").expect("layer").state, S::Drafting);
    assert!(rx.try_recv().is_err());
}

struct PanickingSource;

impl ModelSource for PanickingSource {
    fn load_cel(&self) -> Result<cel_core::Cel, Error> {
        panic!("the source must not be read for an invalid layer name");
    }
}

#[test]
fn test_load_layer_validates_the_name_before_loading() {
    let h = harness();
    assert!(matches!(h.app.load_layer("../bad", &PanickingSource), Err(Error::InvalidLayerName { .. })));
}

#[test]
fn test_invalid_layer_name_message_names_the_limit() {
    let err = cel_app::validate_layer_name(&"x".repeat(101)).expect_err("too long");
    assert!(err.to_string().contains("1 to 100"), "{err}");
}

#[test]
fn test_new_rejects_oversized_event_capacity() {
    let config = AppConfig { event_capacity: cel_app::MAX_EVENT_CAPACITY + 1, ..AppConfig::default() };
    assert!(matches!(config.validate(), Err(Error::InvalidConfig(_))));
    assert!(AppConfig { event_capacity: cel_app::MAX_EVENT_CAPACITY, ..AppConfig::default() }.validate().is_ok());
}

#[test]
fn test_diagram_flags_conflicts_and_changes_below() {
    let h = harness();
    for layer in ["a", "b"] {
        h.app.create_layer(layer).expect("create");
    }
    let rename = |name: &str| Op::UpdateNode {
        id: id("handler"),
        patch: cel_core::NodePatch { name: Some(name.into()), ..Default::default() },
    };
    h.app.apply_ops("a", &[rename("one")]).expect("ops");
    h.app
        .apply_ops(
            "b",
            &[
                rename("two"),
                Op::UpdateEdge {
                    id: id("e1"),
                    patch: cel_core::EdgePatch { label: Some("x".into()), ..Default::default() },
                },
            ],
        )
        .expect("ops");
    let layers = ["a".to_owned(), "b".to_owned()];

    let top = h.app.diagram(None, &layers).expect("top");
    let node = |name: &str| top.nodes.iter().find(|n| n.node.id.as_str() == name).expect("node");
    assert!(node("api").changed_below, "handler inside api changed");
    assert!(!node("api").conflicted, "the conflict is on handler, not api");
    assert!(!node("db").changed_below);
    let e1 = top.edges.iter().find(|e| e.edge.id.as_str() == "e1").expect("e1");
    assert!(!e1.conflicted);

    let inside = h.app.diagram(Some(&id("api")), &layers).expect("inside");
    assert!(inside.nodes[0].conflicted && inside.nodes[0].status == ChangeStatus::Modified);
}

#[test]
fn test_diagram_touched_then_matching_base_is_unchanged() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    let patch = cel_core::NodePatch { name: Some("db is now this".into()), ..Default::default() };
    h.app.apply_ops("l", &[Op::UpdateNode { id: id("db"), patch }]).expect("ops");

    let mut moved = base_model();
    moved.nodes.get_mut(&id("db")).expect("db").name = "db is now this".into();
    h.app.set_base(moved).expect("base");

    let diagram = h.app.diagram(None, &["l".to_owned()]).expect("diagram");
    let db = diagram.nodes.iter().find(|n| n.node.id.as_str() == "db").expect("db");
    assert_eq!((db.status, db.layers.as_slice()), (ChangeStatus::Unchanged, ["l".to_owned()].as_slice()));
}

#[test]
fn test_diagram_changed_below_sees_edges_inside_a_node() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.app.apply_ops("l", &[Op::AddNode { node: node("inner", "component", Some("api"), &[]) }]).expect("ops");
    h.app.apply_ops("l", &[Op::AddEdge { edge: edge("e9", "handler", "inner") }]).expect("ops");
    let top = h.app.diagram(None, &["l".to_owned()]).expect("top");
    let api = top.nodes.iter().find(|n| n.node.id.as_str() == "api").expect("api");
    assert!(api.changed_below);
    assert_eq!(api.child_count, 2);
}

#[test]
fn test_is_editable_unknown_layer_is_an_error() {
    assert!(matches!(harness().app.is_editable("nope"), Err(Error::UnknownLayer(_))));
}

#[test]
fn test_load_read_only_layer_never_takes_over_a_draft() {
    let h = harness();
    h.app.create_layer("x").expect("draft");
    let err =
        h.app.load_read_only_layer("x", &base_model(), &LayerSeed::default()).expect_err("a draft is not adopted");
    assert!(matches!(&err, Error::LayerExists(n) if n == "x"), "{err:?}");
    assert!(h.app.is_editable("x").expect("editable"), "and it stays a draft");
}

#[test]
fn test_load_read_only_layer_makes_a_branch_layer_that_refuses_edits_whatever_its_state() {
    let h = harness();
    let mut branch = base_model();
    branch.nodes.insert(id("n"), node("n", "service", None, &[]));
    h.app.load_read_only_layer("feat", &branch, &LayerSeed::default()).expect("branch layer");
    assert!(!h.app.is_editable("feat").expect("editable"));
    assert_eq!(h.store.get("feat").expect("get").expect("some").origin, LayerOrigin::Branch);
}

fn note(anchor: Anchor, text: &str) -> NewAnnotation {
    NewAnnotation {
        anchor,
        kind: AnnotationKind::Gap,
        severity: AnnotationSeverity::Should,
        text: text.to_owned(),
        author: "reviewer".to_owned(),
    }
}

#[test]
fn test_set_layer_description_stores_and_reads_it_back() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.clock.set(5_000);
    let view = h.app.set_layer_description("l", "Adds a cache.\nSecond line.", "agent-1").expect("set");
    let shown = view.description.expect("description");
    assert!(!shown.stale);
    assert_eq!(
        (shown.description.text.as_str(), shown.description.author.as_str(), shown.description.updated_at),
        ("Adds a cache.\nSecond line.", "agent-1", 5_000)
    );
    assert_eq!(h.app.narration("l").expect("read").description, Some(shown));
    assert!(h.app.narration("l").expect("read").annotations.is_empty());
}

#[test]
fn test_set_layer_description_refuses_bad_input_and_unknown_layers() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    let long = "x".repeat(AppConfig::default().narration.max_description_bytes + 1);
    for (text, author) in [("", "a"), ("  ", "a"), ("ok\u{7}", "a"), (long.as_str(), "a"), ("ok", ""), ("ok", "a\nb")] {
        let err = h.app.set_layer_description("l", text, author).expect_err("refused");
        assert!(
            matches!(
                err,
                Error::EmptyNarrationText { .. }
                    | Error::NarrationControlChar { .. }
                    | Error::NarrationTextTooLong { .. }
            ),
            "{err:?}"
        );
    }
    assert_eq!(h.app.narration("l").expect("read").description, None);
    assert!(matches!(h.app.set_layer_description("nope", "t", "a"), Err(Error::UnknownLayer(n)) if n == "nope"));
    assert!(matches!(h.app.narration("nope"), Err(Error::UnknownLayer(_))));
}

#[test]
fn test_description_goes_stale_only_when_the_branch_changes() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.app.set_layer_description("l", "Adds n1.", "agent").expect("set");
    let stale = || h.app.narration("l").expect("read").description.expect("description").stale;
    assert!(!stale());

    h.app.apply_ops("l", &[add_node_op("n1")]).expect("edit");
    assert!(stale(), "the layer changed after the description was written");

    h.app.set_layer_description("l", "Adds n1.", "agent").expect("rewrite");
    assert!(!stale());
    h.app.generate_spec("l").expect("spec");
    assert!(!stale(), "a spec is not a change to the branch");

    let mut branch = h.app.base();
    branch.nodes.insert(id("n2"), node("n2", "service", None, &[]));
    h.app.replace_layer_model("l", &branch).expect("replace");
    assert!(stale(), "replace_layer_model changed the branch");
    h.app.set_layer_description("l", "Adds n2.", "agent").expect("rewrite");
    h.app.replace_layer_model("l", &branch).expect("same model again");
    assert!(!stale(), "replacing with the same model is not a change");
}

#[test]
fn test_annotate_adds_open_annotations_in_creation_order() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.clock.set(3_000);
    let first = h.app.annotate("l", note(Anchor::Layer, "second by time")).expect("annotate");
    h.clock.set(2_000);
    let second = h.app.annotate("l", note(Anchor::Node(id("api")), "first by time")).expect("annotate");
    assert_eq!((first.status, first.created_at, first.updated_at), (AnnotationStatus::Open, 3_000, 3_000));
    assert_ne!(first.id, second.id);
    let texts: Vec<_> =
        h.app.narration("l").expect("read").annotations.into_iter().map(|a| a.annotation.text).collect();
    assert_eq!(texts, ["first by time", "second by time"]);
}

#[test]
fn test_annotate_works_on_branch_layers_in_every_state() {
    let h = harness();
    let mut branch = h.app.base();
    branch.nodes.insert(id("n1"), node("n1", "service", None, &[]));
    h.app.load_read_only_layer("b", &branch, &LayerSeed::default()).expect("branch layer");
    assert!(!h.app.is_editable("b").expect("editable"));
    for state in [S::Drafting, S::Proposed, S::Approved, S::Implementing, S::InReview, S::Merged, S::Abandoned] {
        set_state(&h, "b", state);
        h.app
            .annotate("b", note(Anchor::Node(id("n1")), "still commentary"))
            .unwrap_or_else(|e| panic!("{state}: {e}"));
        h.app.set_layer_description("b", "text", "a").unwrap_or_else(|e| panic!("{state}: {e}"));
    }
    assert_eq!(h.app.narration("b").expect("read").annotations.len(), 7);
}

#[test]
fn test_annotate_validates_the_anchor_against_base_and_branch() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.app.apply_ops("l", &[add_node_op("n1")]).expect("edit");
    let accepted = [Anchor::Layer, Anchor::Node(id("api")), Anchor::Edge(id("e1")), Anchor::Node(id("n1"))];
    for anchor in accepted {
        h.app.annotate("l", note(anchor.clone(), "ok")).unwrap_or_else(|e| panic!("{anchor}: {e}"));
    }
    for anchor in
        [Anchor::Node(id("ghost")), Anchor::Edge(id("ghost")), Anchor::Edge(id("api")), Anchor::Node(id("e1"))]
    {
        let err = h.app.annotate("l", note(anchor.clone(), "no")).expect_err("refused");
        assert!(matches!(err, Error::UnknownAnchor { anchor: ref got, .. } if *got == anchor), "{err:?}");
    }
    assert_eq!(h.app.narration("l").expect("read").annotations.len(), 4, "refusals store nothing");
}

#[test]
fn test_annotate_refuses_past_the_count_limit() {
    let narration = cel_app::NarrationLimits { max_annotations_per_layer: 2, ..Default::default() };
    let store = Arc::new(InMemoryLayerStore::new());
    let app = App::new(
        store,
        Arc::new(NeverMerged),
        FakeClock::default(),
        CountingEntropy(0),
        AppConfig { narration, ..AppConfig::default() },
    )
    .expect("app");
    app.create_layer("l").expect("create");
    for _ in 0..2 {
        app.annotate("l", note(Anchor::Layer, "t")).expect("within the limit");
    }
    let err = app.annotate("l", note(Anchor::Layer, "t")).expect_err("over");
    assert!(matches!(err, Error::TooManyAnnotations { limit: 2, .. }), "{err:?}");
    assert_eq!(app.narration("l").expect("read").annotations.len(), 2);
}

#[test]
fn test_annotate_refuses_bad_text_and_authors() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    let bad_author = NewAnnotation { author: " ".to_owned(), ..note(Anchor::Layer, "t") };
    assert!(matches!(
        h.app.annotate("l", bad_author),
        Err(Error::EmptyNarrationText { field: NarrationField::Author })
    ));
    assert!(matches!(h.app.annotate("l", note(Anchor::Layer, " ")), Err(Error::EmptyNarrationText { .. })));
    let long = "x".repeat(AppConfig::default().narration.max_annotation_bytes + 1);
    assert!(matches!(h.app.annotate("l", note(Anchor::Layer, &long)), Err(Error::NarrationTextTooLong { .. })));
    assert!(matches!(h.app.annotate("nope", note(Anchor::Layer, "t")), Err(Error::UnknownLayer(_))));
}

#[test]
fn test_set_annotation_status_resolves_dismisses_and_reopens() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.clock.set(2_000);
    let created = h.app.annotate("l", note(Anchor::Layer, "t")).expect("annotate");
    assert_eq!(created.status_by, None, "nobody changed it yet");
    h.clock.set(9_000);
    for (status, by) in [
        (AnnotationStatus::Resolved, "reviewer"),
        (AnnotationStatus::Dismissed, "lead"),
        (AnnotationStatus::Open, "reviewer"),
    ] {
        let changed = h.app.set_annotation_status("l", &created.id, status, by).expect("status");
        assert_eq!((changed.status, changed.created_at, changed.updated_at), (status, 2_000, 9_000));
        assert_eq!(changed.status_by.as_deref(), Some(by));
        assert_eq!(h.app.narration("l").expect("read").annotations[0].annotation, changed);
    }
    let ghost = id("ghost");
    let err = h.app.set_annotation_status("l", &ghost, AnnotationStatus::Resolved, "a").expect_err("unknown");
    assert!(matches!(err, Error::UnknownAnnotation { id: ref got, .. } if *got == ghost), "{err:?}");
    let err = h.app.set_annotation_status("l", &created.id, AnnotationStatus::Resolved, "").expect_err("author");
    assert!(
        matches!(
            err,
            Error::NarrationTextTooLong { .. } | Error::EmptyNarrationText { .. } | Error::NarrationControlChar { .. }
        ),
        "{err:?}"
    );
    assert!(matches!(
        h.app.set_annotation_status("nope", &created.id, AnnotationStatus::Open, "a"),
        Err(Error::UnknownLayer(_))
    ));
}

#[test]
fn test_annotation_is_orphaned_after_its_element_leaves_the_layer() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.app.apply_ops("l", &[add_node_op("n1")]).expect("edit");
    h.app.annotate("l", note(Anchor::Node(id("n1")), "added")).expect("annotate");
    h.app.annotate("l", note(Anchor::Node(id("db")), "base node")).expect("annotate");
    let orphaned =
        || -> Vec<bool> { h.app.narration("l").expect("read").annotations.iter().map(|a| a.orphaned).collect() };
    assert_eq!(orphaned(), [false, false]);

    h.app.apply_ops("l", &[Op::RemoveNode { id: id("n1") }]).expect("remove the added node");
    assert_eq!(orphaned(), [true, false], "n1 is in neither the base nor the branch now");

    h.app.apply_ops("l", &[Op::RemoveEdge { id: id("e1") }, Op::RemoveEdge { id: id("e2") }]).expect("edit");
    h.app.apply_ops("l", &[Op::RemoveNode { id: id("db") }]).expect("a layer removes a base node");
    assert_eq!(orphaned(), [true, false], "a node the layer removes is still in the base");
}

#[test]
fn test_narration_survives_replace_layer_model_and_a_seeded_branch_layer() {
    let h = harness();
    let mut branch = h.app.base();
    branch.nodes.insert(id("n1"), node("n1", "service", None, &[]));
    h.app.load_read_only_layer("origin/feat", &branch, &LayerSeed::default()).expect("load");
    h.app.set_layer_description("origin/feat", "From a teammate.", "mate").expect("describe");
    let note_id = h.app.annotate("origin/feat", note(Anchor::Node(id("n1")), "t")).expect("annotate").id;

    branch.nodes.insert(id("n2"), node("n2", "service", None, &[]));
    h.app.replace_layer_model("origin/feat", &branch).expect("replace");
    let kept = h.app.narration("origin/feat").expect("read");
    assert_eq!(kept.annotations.len(), 1);
    assert!(kept.description.expect("description").stale);

    let siblings = ["origin/feat".to_owned()];
    h.app
        .load_read_only_layer("feat", &branch, &LayerSeed { siblings: &siblings, fetched_branch: None })
        .expect("seed");
    let seeded = h.app.narration("feat").expect("read");
    assert_eq!(seeded.annotations[0].annotation.id, note_id);
    assert_eq!(seeded.description.expect("description").description.text, "From a teammate.");
}

#[test]
fn test_narration_survives_a_restart_with_a_persistent_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let open = || {
        let store = cel_app::FileLayerStore::new(
            dir.path().join("layers"),
            &cel_app::StoreConfig::default(),
            cel_app::Services::system().expect("services"),
        );
        let app = App::new(
            Arc::new(store),
            Arc::new(NeverMerged),
            FakeClock::default(),
            CountingEntropy(0),
            AppConfig::default(),
        )
        .expect("app");
        app.set_base(base_model()).expect("base");
        app
    };
    let before = {
        let app = open();
        app.create_layer("l").expect("create");
        app.set_layer_description("l", "Persistent.", "agent").expect("describe");
        app.annotate("l", note(Anchor::Edge(id("e1")), "kept")).expect("annotate");
        app.narration("l").expect("read")
    };
    assert_eq!(open().narration("l").expect("read after restart"), before);
}

#[test]
fn test_narration_writes_emit_one_event_and_leave_the_spec_fresh() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.app.generate_spec("l").expect("spec");
    let mut events = h.app.subscribe();
    let before = h.app.layer("l").expect("layer");

    h.app.set_layer_description("l", "t", "a").expect("describe");
    let annotation = h.app.annotate("l", note(Anchor::Layer, "t")).expect("annotate");
    h.app.set_annotation_status("l", &annotation.id, AnnotationStatus::Resolved, "a").expect("status");

    for expected_version in [before.version + 1, before.version + 2, before.version + 3] {
        let event = events.try_recv().expect("an event per write");
        assert_eq!(
            (event.layer.as_deref(), event.version, event.change),
            (Some("l"), Some(expected_version), AppChange::NarrationChanged)
        );
    }
    assert!(events.try_recv().is_err(), "no event for the reads");
    let after = h.app.layer("l").expect("layer");
    assert!(after.has_spec, "narration does not stale the spec");
    assert_eq!((after.updated_at, after.change_count), (before.updated_at, before.change_count));
}

fn racing_app(
    conflicts: usize,
    rival: impl Fn(&mut LayerRecord) + Send + Sync + 'static,
) -> (TestApp, Arc<racing_layers::RacingLayers>) {
    let store: Arc<dyn LayerStore> = Arc::new(InMemoryLayerStore::new());
    let racing = Arc::new(racing_layers::RacingLayers::new(store, conflicts, rival));
    let clock = FakeClock::default();
    clock.set(1_000);
    let shared: Arc<dyn LayerStore> = racing.clone();
    let app = App::new(shared, Arc::new(NeverMerged), clock, CountingEntropy(0), AppConfig::default()).expect("app");
    app.set_base(base_model()).expect("base");
    app.create_layer("l").expect("create");
    (app, racing)
}

fn bump(record: &mut LayerRecord) {
    record.updated_at += 1;
}

#[test]
fn test_narration_write_retries_a_lost_race() {
    let (app, racing) = racing_app(1, bump);
    let mut events = app.subscribe();
    let before = app.layer("l").expect("layer");
    let annotation = app.annotate("l", note(Anchor::Layer, "t")).expect("lands after one retry");
    let after = app.layer("l").expect("layer");
    assert_eq!(after.version, before.version + 2, "the rival's write and ours");
    assert_eq!(racing.puts_seen(), 2);
    assert_eq!(app.narration("l").expect("read").annotations[0].annotation, annotation);
    assert_eq!(events.try_recv().expect("one event").version, Some(after.version));
    assert!(events.try_recv().is_err(), "the lost attempt announced nothing");
}

#[test]
fn test_narration_write_gives_up_with_stale_version_after_its_attempts() {
    let attempts = AppConfig::default().narration.write_attempts;
    let (app, racing) = racing_app(attempts, bump);
    let mut events = app.subscribe();
    let err = app.annotate("l", note(Anchor::Layer, "t")).expect_err("every attempt lost");
    assert!(matches!(err, Error::StaleVersion { .. }), "{err:?}");
    assert_eq!(racing.puts_seen(), attempts);
    assert!(app.narration("l").expect("read").annotations.is_empty(), "nothing half-written");
    assert!(events.try_recv().is_err());

    let (app, _) = racing_app(attempts - 1, bump);
    app.annotate("l", note(Anchor::Layer, "t")).expect("the last attempt wins");
}

#[test]
fn test_narration_retry_recomputes_the_edit_from_the_fresh_record() {
    let (app, racing) = racing_app(0, |record| record.changes = cel_core::Diff::new());
    app.apply_ops("l", &[add_node_op("n1")]).expect("edit");
    racing.arm(1);
    app.set_layer_description("l", "adds n1", "agent").expect("describe");
    let view = app.narration("l").expect("read");
    assert!(!view.description.expect("description").stale, "digest taken from the record the write landed on");
    assert_eq!(app.layer("l").expect("layer").change_count, 0, "the rival's change survived");
}

#[test]
fn test_set_layer_description_with_the_same_text_is_a_no_op_until_it_goes_stale() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    h.app.set_layer_description("l", "same", "agent").expect("describe");
    let mut events = h.app.subscribe();
    let version = h.app.layer("l").expect("layer").version;
    h.clock.set(5_000);

    let again = h.app.set_layer_description("l", "same", "agent").expect("describe again");
    assert_eq!(h.app.layer("l").expect("layer").version, version, "nothing written");
    assert_eq!(again.description.expect("description").description.updated_at, 1_000);
    assert!(events.try_recv().is_err(), "nothing announced");

    h.app.set_layer_description("l", "same", "someone else").expect("another author");
    h.app.set_layer_description("l", "other", "someone else").expect("another text");
    assert_eq!(h.app.layer("l").expect("layer").version, version + 2);

    h.app.apply_ops("l", &[add_node_op("n1")]).expect("edit makes it stale");
    let version = h.app.layer("l").expect("layer").version;
    let fresh = h.app.set_layer_description("l", "other", "someone else").expect("restate");
    assert_eq!(h.app.layer("l").expect("layer").version, version + 1, "a stale description is rewritten");
    assert!(!fresh.description.expect("description").stale);
}

#[test]
fn test_set_annotation_status_to_the_same_status_is_a_no_op() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    let created = h.app.annotate("l", note(Anchor::Layer, "t")).expect("annotate");
    let first = h.app.set_annotation_status("l", &created.id, AnnotationStatus::Resolved, "ann").expect("resolve");
    let mut events = h.app.subscribe();
    let version = h.app.layer("l").expect("layer").version;
    h.clock.set(9_000);

    let again = h.app.set_annotation_status("l", &created.id, AnnotationStatus::Resolved, "bob").expect("again");
    assert_eq!(again, first, "who and when stay as they were");
    assert_eq!(h.app.layer("l").expect("layer").version, version);
    assert!(events.try_recv().is_err());
    let open = h.app.set_annotation_status("l", &created.id, AnnotationStatus::Open, "bob").expect("not a no-op");
    assert_eq!((open.status_by.as_deref(), open.updated_at), (Some("bob"), 9_000));
}

#[test]
fn test_annotate_validates_before_reading_the_store_or_drawing_an_id() {
    let h = harness();
    let first_id = || harness().app.next_id().expect("id");
    let blank = NewAnnotation { text: " ".to_owned(), ..note(Anchor::Layer, "t") };
    let err = h.app.annotate("no-such-layer", blank).expect_err("refused");
    assert!(matches!(err, Error::EmptyNarrationText { field: NarrationField::Annotation }), "{err:?}");
    let err = h.app.set_layer_description("no-such-layer", "", "a").expect_err("refused");
    assert!(matches!(err, Error::EmptyNarrationText { .. }), "{err:?}");
    assert_eq!(h.app.next_id().expect("id"), first_id(), "a refused annotation draws no id");
}

#[test]
fn test_layer_info_summarizes_narration_without_reading_it() {
    let h = harness();
    let bare = h.app.create_layer("l").expect("create");
    assert_eq!((bare.open_annotations, bare.highest_open_severity, bare.description_stale), (0, None, None));

    let with_severity = |severity, text: &str| NewAnnotation { severity, ..note(Anchor::Layer, text) };
    h.app.set_layer_description("l", "d", "a").expect("describe");
    h.app.annotate("l", with_severity(AnnotationSeverity::Info, "i")).expect("annotate");
    let must = h.app.annotate("l", with_severity(AnnotationSeverity::Must, "m")).expect("annotate");
    h.app.annotate("l", with_severity(AnnotationSeverity::Should, "s")).expect("annotate");
    let info = h.app.layer("l").expect("layer");
    assert_eq!(
        (info.open_annotations, info.highest_open_severity, info.description_stale),
        (3, Some(AnnotationSeverity::Must), Some(false))
    );

    h.app.set_annotation_status("l", &must.id, AnnotationStatus::Resolved, "a").expect("resolve");
    h.app.apply_ops("l", &[add_node_op("n1")]).expect("edit");
    let info = h.app.layers().expect("layers").remove(0);
    assert_eq!(
        (info.open_annotations, info.highest_open_severity, info.description_stale),
        (2, Some(AnnotationSeverity::Should), Some(true))
    );
}

#[test]
fn test_load_read_only_layer_over_a_moved_branch_keeps_narration_and_stales_the_description() {
    let h = harness();
    let mut branch = h.app.base();
    branch.nodes.insert(id("n1"), node("n1", "service", None, &[]));
    h.app.load_read_only_layer("origin/feat", &branch, &LayerSeed::default()).expect("load");
    h.app.set_layer_description("origin/feat", "Adds n1.", "mate").expect("describe");
    let annotation = h.app.annotate("origin/feat", note(Anchor::Node(id("n1")), "t")).expect("annotate");
    assert_eq!(h.app.layer("origin/feat").expect("layer").description_stale, Some(false));

    branch.nodes.insert(id("n2"), node("n2", "service", None, &[]));
    let info = h.app.load_read_only_layer("origin/feat", &branch, &LayerSeed::default()).expect("branch moved");
    assert_eq!((info.change_count, info.description_stale, info.open_annotations), (2, Some(true), 1));
    let view = h.app.narration("origin/feat").expect("read");
    assert_eq!(view.annotations[0].annotation, annotation);
    assert!(view.description.expect("description").stale);
}

#[test]
fn test_two_apps_over_one_file_store_both_land_their_annotations() {
    let dir = tempfile::tempdir().expect("tempdir");
    let open = |seed: u8| {
        let store = cel_app::FileLayerStore::new(
            dir.path().join("layers"),
            &cel_app::StoreConfig::default(),
            cel_app::Services::system().expect("services"),
        );
        let app = App::new(
            Arc::new(store),
            Arc::new(NeverMerged),
            FakeClock::default(),
            CountingEntropy(seed),
            AppConfig::default(),
        )
        .expect("app");
        app.set_base(base_model()).expect("base");
        app
    };
    // Entropy is random in production; counting generators need distinct seeds to not collide.
    let (first, second) = (open(0), open(100));
    first.create_layer("l").expect("create");
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for (app, text) in [(&first, "from first"), (&second, "from second")] {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                app.annotate("l", note(Anchor::Layer, text)).expect("lands, retrying a lost race");
            });
        }
    });
    first.annotate("l", note(Anchor::Layer, "again from first")).expect("annotate");
    second.annotate("l", note(Anchor::Layer, "again from second")).expect("annotate");
    let texts: BTreeSet<String> =
        open(200).narration("l").expect("read").annotations.into_iter().map(|a| a.annotation.text).collect();
    let want: BTreeSet<String> =
        ["from first", "from second", "again from first", "again from second"].into_iter().map(str::to_owned).collect();
    assert_eq!(texts, want, "nothing lost");
}
