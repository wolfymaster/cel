mod common;

use std::collections::BTreeSet;
use std::sync::Arc;

use canvas_app::{
    App, AppChange, AppConfig, ChangeStatus, Error, FactSource, InMemoryLayerStore, LayerListing, LayerOrigin,
    LayerRecord, LayerSeed, LayerStore, ModelSource, NeverMerged, Pruned, SearchField,
};
use canvas_core::{LifecycleEvent as E, LifecycleState as S, Op, Ref};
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
    assert!(matches!(err, Error::Core(canvas_core::Error::GuardFailed { guard: canvas_core::Guard::HasSpec, .. })));
    assert_eq!(h.app.layer("l").expect("layer").state, S::Proposed);

    h.app.generate_spec("l").expect("spec");
    assert!(h.app.layer("l").expect("layer").has_spec);
    assert_eq!(h.app.transition("l", E::Approve).expect("approve"), S::Approved);
}

#[test]
fn test_transition_merge_follows_fact_source() {
    for (merged_into_main, expected) in [(false, false), (true, true)] {
        let h = harness_with(Arc::new(FixedFacts(merged_into_main)));
        h.app.create_layer("l").expect("create");
        set_state(&h, "l", S::InReview);
        assert_eq!(h.app.valid_events("l").expect("events").contains(&E::Merge), expected);
        assert_eq!(h.app.transition("l", E::Merge).is_ok(), expected);
    }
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
        assert_eq!(canvas_app::validate_layer_name(name).is_ok(), ok, "{name:?}");
    }
}

#[test]
fn test_create_layer_duplicate_and_bad_name() {
    let h = harness();
    h.app.create_layer("l").expect("create");
    assert!(matches!(h.app.create_layer("l"), Err(Error::LayerExists(_))));
    assert!(matches!(h.app.create_layer("../x"), Err(Error::InvalidLayerName { .. })));
}

fn narration_config(change: impl FnOnce(&mut canvas_app::NarrationLimits)) -> AppConfig {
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
    assert!(matches!(h.app.set_base(broken), Err(Error::Core(canvas_core::Error::InvalidModel(_)))));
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
    assert!(matches!(h.app.diagram(Some(&id("ghost")), &[]), Err(Error::Core(canvas_core::Error::UnknownNode(_)))));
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
                    patch: canvas_core::NodePatch { name: Some("renamed".into()), ..Default::default() },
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
        let patch = canvas_core::NodePatch { name: Some(name.into()), ..Default::default() };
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
        Err(Error::Core(canvas_core::Error::GuardFailed { guard: canvas_core::Guard::HasSpec, .. }))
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

    let outcomes: Vec<Result<canvas_app::Applied, Error>> = std::thread::scope(|scope| {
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
    h.app.create_layer("l").expect("create");
    let mut rx = h.app.subscribe();
    assert!(matches!(h.app.transition("l", E::Propose), Err(Error::Facts(_))));
    assert!(matches!(h.app.valid_events("l"), Err(Error::Facts(_))));
    assert_eq!(h.app.layer("l").expect("layer").state, S::Drafting);
    assert!(rx.try_recv().is_err());
}

struct PanickingSource;

impl ModelSource for PanickingSource {
    fn load_canvas(&self) -> Result<canvas_core::Canvas, Error> {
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
    let err = canvas_app::validate_layer_name(&"x".repeat(101)).expect_err("too long");
    assert!(err.to_string().contains("1 to 100"), "{err}");
}

#[test]
fn test_new_rejects_oversized_event_capacity() {
    let config = AppConfig { event_capacity: canvas_app::MAX_EVENT_CAPACITY + 1, ..AppConfig::default() };
    assert!(matches!(config.validate(), Err(Error::InvalidConfig(_))));
    assert!(AppConfig { event_capacity: canvas_app::MAX_EVENT_CAPACITY, ..AppConfig::default() }.validate().is_ok());
}

#[test]
fn test_diagram_flags_conflicts_and_changes_below() {
    let h = harness();
    for layer in ["a", "b"] {
        h.app.create_layer(layer).expect("create");
    }
    let rename = |name: &str| Op::UpdateNode {
        id: id("handler"),
        patch: canvas_core::NodePatch { name: Some(name.into()), ..Default::default() },
    };
    h.app.apply_ops("a", &[rename("one")]).expect("ops");
    h.app
        .apply_ops(
            "b",
            &[
                rename("two"),
                Op::UpdateEdge {
                    id: id("e1"),
                    patch: canvas_core::EdgePatch { label: Some("x".into()), ..Default::default() },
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
    let patch = canvas_core::NodePatch { name: Some("db is now this".into()), ..Default::default() };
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
