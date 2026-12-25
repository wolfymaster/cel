//! Helpers shared by the integration tests: model builders, a real server on an ephemeral port,
//! and a minimal SSE reader.

#![allow(dead_code, reason = "each test binary uses a different subset")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use cel_app::{App, AppConfig, InMemoryLayerStore, LiveApp, NeverMerged, OsEntropy, SourceSpec, SystemClock};
use cel_core::{Edge, Id, Kind, Model, Node};
use cel_server::{Error, LayoutConfig, ModelSource, ServerConfig, ServerState, StreamConfig};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub const WAIT: Duration = Duration::from_secs(5);

pub fn id(raw: &str) -> Id {
    Id::new(raw).expect("test ids are valid")
}

pub fn node(raw: &str, parent: Option<&str>, tags: &[&str]) -> Node {
    Node {
        id: id(raw),
        kind: Kind::new("service").expect("kind"),
        name: format!("{raw} name"),
        parent_id: parent.map(id),
        tags: tags.iter().map(|t| (*t).to_owned()).collect(),
        contract: String::new(),
        code_refs: Vec::new(),
        notes: String::new(),
        props: std::collections::BTreeMap::new(),
    }
}

pub fn edge(raw: &str, from: &str, to: &str) -> Edge {
    Edge { id: id(raw), from: id(from), to: id(to), kind: Kind::new("calls").expect("kind"), label: String::new() }
}

/// api (area:core) holding handler, db, and an edge api -> db.
pub fn base_model() -> Model {
    let mut model = Model::new();
    for n in [node("api", None, &["area:core"]), node("handler", Some("api"), &[]), node("db", None, &[])] {
        model.nodes.insert(n.id.clone(), n);
    }
    let e = edge("e1", "api", "db");
    model.edges.insert(e.id.clone(), e);
    model
}

pub fn app_with_base() -> Arc<LiveApp> {
    app_with_config(AppConfig::default())
}

pub fn app_with_config(config: AppConfig) -> Arc<LiveApp> {
    app_over_store(Arc::new(InMemoryLayerStore::new()), config)
}

/// The base app over a store the caller keeps a handle to, so tests can write records behind the app's back.
pub fn app_over_store(store: Arc<InMemoryLayerStore>, config: AppConfig) -> Arc<LiveApp> {
    let app = App::new(
        store,
        Arc::new(NeverMerged),
        SystemClock::new().expect("clock"),
        OsEntropy::new().expect("entropy"),
        config,
    )
    .expect("app");
    app.set_base(base_model()).expect("base");
    Arc::new(app)
}

pub struct Served {
    pub addr: SocketAddr,
    pub shutdown: CancellationToken,
    pub task: JoinHandle<Result<(), Error>>,
}

impl Served {
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

/// Serves the real router for `app` on 127.0.0.1:0; the server stops when `shutdown` is cancelled.
pub async fn serve(app: Arc<LiveApp>) -> Served {
    serve_state(ServerState::new(app, LayoutConfig::default(), StreamConfig::default()).expect("state")).await
}

/// Like `serve`, for a state the test set up itself.
pub async fn serve_state(state: ServerState) -> Served {
    let app = Arc::clone(state.app());
    let shutdown = state.shutdown_token();
    let listener = cel_server::bind("127.0.0.1:0".parse().expect("addr")).await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let stop = shutdown.clone();
    let config = ServerConfig {
        source: ModelSource::Fixed { base: SourceSpec::Dir(".".into()), layers: Vec::new() },
        bind: addr,
        allowed_hosts: Vec::new(),
        shutdown_timeout: WAIT,
        layout: LayoutConfig::default(),
        stream: StreamConfig::default(),
    };
    let mcp = cel_server::mcp_service(app, &config, &shutdown);
    let task = tokio::spawn(cel_server::serve(
        listener,
        cel_server::with_mcp(cel_server::router(state), mcp),
        shutdown.clone(),
        async move { stop.cancelled().await },
        WAIT,
    ));
    Served { addr, shutdown, task }
}

pub struct SseReader {
    response: reqwest::Response,
    buffer: String,
}

impl SseReader {
    /// Opens `/stream` with the given Datastar signals.
    pub async fn open(served: &Served, signals: serde_json::Value) -> Self {
        Self::open_at(served, "/stream", signals).await
    }

    /// `open` for the stream at `path`, such as a project's own.
    pub async fn open_at(served: &Served, path: &str, signals: serde_json::Value) -> Self {
        let request = reqwest::Client::new().get(served.url(path)).query(&[("datastar", signals.to_string())]);
        Self::send(request).await
    }

    /// Opens the stream at `path`, which takes no signals.
    pub async fn open_path(served: &Served, path: &str) -> Self {
        Self::send(reqwest::Client::new().get(served.url(path))).await
    }

    async fn send(request: reqwest::RequestBuilder) -> Self {
        let response =
            tokio::time::timeout(WAIT, request.send()).await.expect("stream opens in time").expect("stream request");
        assert_eq!(response.status(), 200);
        Self { response, buffer: String::new() }
    }

    /// The next SSE frame, or `None` when the server closed the stream.
    pub async fn next_frame(&mut self) -> Option<String> {
        loop {
            if let Some(end) = self.buffer.find("\n\n") {
                let frame: String = self.buffer.drain(..end + 2).collect();
                return Some(frame);
            }
            let chunk =
                tokio::time::timeout(WAIT, self.response.chunk()).await.expect("frame arrives in time").expect("read");
            self.buffer.push_str(&String::from_utf8_lossy(&chunk?));
        }
    }

    /// Frames until one contains `needle`; returns that frame.
    pub async fn until(&mut self, needle: &str) -> String {
        loop {
            let frame = self.next_frame().await.unwrap_or_else(|| panic!("stream ended before {needle:?}"));
            if frame.contains(needle) {
                return frame;
            }
        }
    }
}

/// The class tokens of the element with DOM id `dom_id` in `text`, empty when it is absent.
pub fn classes_of(text: &str, dom_id: &str) -> Vec<String> {
    let marker = format!(r#"id="{dom_id}" class=""#);
    let Some(start) = text.find(&marker).map(|at| at + marker.len()) else {
        return Vec::new();
    };
    text[start..].split('"').next().unwrap_or("").split_whitespace().map(str::to_owned).collect()
}

/// Whether the element with DOM id `dom_id` in `text` carries every class in `expected`.
pub fn has_classes(text: &str, dom_id: &str, expected: &[&str]) -> bool {
    let classes = classes_of(text, dom_id);
    expected.iter().all(|c| classes.iter().any(|have| have == c))
}
