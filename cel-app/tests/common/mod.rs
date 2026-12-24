//! Helpers shared by every integration test file.

#![allow(dead_code, reason = "each test binary uses a different subset")]

pub mod fake_store;
pub mod racing_layers;
pub mod remote_rig;
pub mod s3_server;
pub mod spy_store;
pub mod store_support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cel_app::{
    App, AppConfig, BackendId, ConfigOrigin, Error, FactSource, GitRepo, InMemoryLayerStore, LayerStore, LiveApp,
    NeverMerged, RepoConfig, RepoWatcher, ResolvedStore, Services, StoreConfig, StoreEnv, StoreSpec, StoreWiring,
    SystemClock, live_repo_app,
};
use cel_core::{Clock, Edge, Entropy, Id, Kind, Model, Node, Statechart, serialize};

/// `live_repo_app` over the project's own `.cel/`, the store a project has until it chooses another.
pub fn live_in_repo(
    path: &std::path::Path,
    repo_config: RepoConfig,
    config: AppConfig,
) -> Result<(LiveApp, RepoWatcher<SystemClock>), Error> {
    let project = GitRepo::new(path, &config, &repo_config)?;
    let wiring = StoreWiring {
        resolved: ResolvedStore {
            spec: StoreSpec::new(BackendId::IN_REPO.as_str(), "")?,
            origin: ConfigOrigin::Default,
            working_copy: None,
        },
        env: StoreEnv::default(),
        config: StoreConfig::default(),
        services: Services::system()?,
        branch: None,
    };
    let live = live_repo_app(project, wiring, repo_config, config)?;
    Ok((live.app, live.watcher))
}

pub fn id(raw: &str) -> Id {
    Id::new(raw).expect("test ids are valid")
}

pub fn node(raw: &str, kind: &str, parent: Option<&str>, tags: &[&str]) -> Node {
    Node {
        id: id(raw),
        kind: Kind::new(kind).expect("test kinds are valid"),
        name: format!("{raw} name"),
        parent_id: parent.map(id),
        tags: tags.iter().map(|t| (*t).to_owned()).collect(),
        contract: String::new(),
        code_refs: Vec::new(),
        notes: String::new(),
        props: Default::default(),
    }
}

pub fn edge(raw: &str, from: &str, to: &str) -> Edge {
    Edge { id: id(raw), from: id(from), to: id(to), kind: Kind::new("calls").expect("kind"), label: String::new() }
}

pub fn chart(json: serde_json::Value) -> Statechart {
    serde_json::from_value(json).expect("test chart is valid")
}

/// api (area:core) holding handler, db, and a statechart node `flow`; edges api->db and
/// handler->db.
pub fn base_model() -> Model {
    let mut model = Model::new();
    for n in [
        node("api", "service", None, &["area:core", "area:other"]),
        node("handler", "component", Some("api"), &[]),
        node("db", "store", None, &["Persistence"]),
        node("flow", "statechart", None, &[]),
    ] {
        model.nodes.insert(n.id.clone(), n);
    }
    for e in [edge("e1", "api", "db"), edge("e2", "handler", "db")] {
        model.edges.insert(e.id.clone(), e);
    }
    model.machines.insert(id("flow"), flow_chart(&["idle", "busy"]));
    model
}

/// A two-level machine whose child states are `states`; the first is initial.
pub fn flow_chart(states: &[&str]) -> Statechart {
    let children: Vec<_> = states
        .iter()
        .map(|s| {
            serde_json::json!({"id": format!("s-{s}"), "name": s, "kind": "atomic", "initial": null,
                "entry": [], "exit": [], "transitions": [], "states": []})
        })
        .collect();
    chart(serde_json::json!({"root": {"id": "root", "name": "flow", "kind": "compound",
        "initial": format!("s-{}", states[0]), "entry": [], "exit": [], "transitions": [], "states": children}}))
}

#[derive(Clone, Default)]
pub struct FakeClock(pub Arc<AtomicU64>);

impl FakeClock {
    pub fn set(&self, millis: u64) {
        self.0.store(millis, Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now_millis(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

pub struct CountingEntropy(pub u8);

impl Entropy for CountingEntropy {
    fn fill(&mut self, buf: &mut [u8]) -> Result<(), cel_core::Error> {
        buf.fill(0);
        buf[0] = self.0;
        self.0 = self.0.wrapping_add(1);
        Ok(())
    }
}

/// A `FactSource` whose answer a test sets.
pub struct FixedFacts(pub bool);

impl FactSource for FixedFacts {
    fn head_is_ancestor_of_main(&self, _layer: &str) -> Result<bool, cel_app::Error> {
        Ok(self.0)
    }
}

pub type TestApp = App<FakeClock, CountingEntropy>;

pub struct Harness {
    pub app: TestApp,
    pub store: Arc<InMemoryLayerStore>,
    pub clock: FakeClock,
}

pub fn harness_with(facts: Arc<dyn FactSource>) -> Harness {
    let store = Arc::new(InMemoryLayerStore::new());
    let clock = FakeClock::default();
    clock.set(1_000);
    let shared: Arc<dyn LayerStore> = store.clone();
    let app = App::new(shared, facts, clock.clone(), CountingEntropy(0), AppConfig::default()).expect("app");
    app.set_base(base_model()).expect("base");
    Harness { app, store, clock }
}

pub fn harness() -> Harness {
    harness_with(Arc::new(NeverMerged))
}

/// The `.cel/` files of `model`, keyed by repo-relative path.
pub fn files_of(model: &Model) -> BTreeMap<String, String> {
    serialize(model).expect("serialize")
}
