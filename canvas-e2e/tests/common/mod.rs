//! Helpers shared by the end-to-end tests: model builders, a real server on an ephemeral port,
//! an SSE reader and an MCP agent client.

#![allow(dead_code, reason = "each test binary uses a different subset")]

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use canvas_core::{Canvas, Id, Kind, LifecycleEvent, Manifest, Model, Node, serialize, serialize_canvas};
use canvas_server::{Cli, ServerConfig, ServerError};
use clap::Parser;
use rmcp::model::{CallToolRequestParams, CallToolResult, JsonObject};
use rmcp::service::{NotificationContext, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{ClientHandler, RoleClient, ServiceExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub const WAIT: Duration = Duration::from_secs(10);
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
pub const SSE_ENDING: &str = "\n\n";

pub fn id(raw: &str) -> Id {
    Id::new(raw).expect("test ids are valid")
}

pub fn node(raw: &str, kind: &str, parent: Option<&str>, tags: &[&str]) -> Node {
    Node {
        id: id(raw),
        kind: Kind::new(kind).expect("kind"),
        name: format!("{raw} name"),
        parent_id: parent.map(id),
        tags: tags.iter().map(|t| (*t).to_owned()).collect(),
        contract: String::new(),
        code_refs: Vec::new(),
        notes: String::new(),
        props: std::collections::BTreeMap::new(),
    }
}

pub fn base_model() -> Model {
    let mut model = Model::new();
    for n in [node("api", "service", None, &["area:core"]), node("db", "store", None, &[])] {
        model.nodes.insert(n.id.clone(), n);
    }
    let edge = canvas_core::Edge {
        id: id("e1"),
        from: id("api"),
        to: id("db"),
        kind: Kind::new("calls").expect("kind"),
        label: String::new(),
    };
    model.edges.insert(edge.id.clone(), edge);
    model
}

/// Replaces `.canvas/` under `dir` with `model`, plus `manifest` when given.
pub fn write_canvas(dir: &Path, model: &Model, manifest: Option<&Manifest>) {
    let canvas = dir.join(".canvas");
    if canvas.exists() {
        fs::remove_dir_all(&canvas).expect("clear");
    }
    let files = match manifest {
        None => serialize(model),
        Some(manifest) => serialize_canvas(&Canvas {
            model: model.clone(),
            manifest: Some(manifest.clone()),
            guide: None,
            rules: Default::default(),
        }),
    };
    for (path, text) in files.expect("serialize") {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        fs::write(target, text).expect("write");
    }
}

pub fn git(repo: &Path, args: &[&str]) {
    let output = git_command(repo).args(args).output().expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

pub fn config_from(args: &[&str]) -> ServerConfig {
    let cli = Cli::try_parse_from(["canvas-server", "--bind", "127.0.0.1:0"].into_iter().chain(args.iter().copied()))
        .expect("cli parses");
    ServerConfig::from_cli(cli, canvas_app::StoreEnv::default()).expect("config validates")
}

pub struct Served {
    pub addr: std::net::SocketAddr,
    pub shutdown: CancellationToken,
    pub task: JoinHandle<Result<(), ServerError>>,
}

impl Served {
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// Cancels the server and checks that every open stream ends and the server exits cleanly.
    pub async fn stop(self, streams: Vec<SseReader>) {
        self.shutdown.cancel();
        for mut stream in streams {
            stream.drain().await;
        }
        tokio::time::timeout(WAIT, self.task).await.expect("server exits in time").expect("join").expect("clean exit");
    }
}

/// The `canvas-server` binary's `run` without signal handling: `prepare` loads the models and
/// binds, `serve` runs until the shutdown token, which stands in for SIGINT, is cancelled.
pub async fn start(mut config: ServerConfig) -> Served {
    config.shutdown_timeout = SHUTDOWN_TIMEOUT;
    let prepared = tokio::time::timeout(WAIT, canvas_server::prepare(&config))
        .await
        .expect("models load in time")
        .expect("server prepares");
    let addr = prepared.local_addr().expect("local addr");
    let shutdown = prepared.shutdown_token();
    let stop = shutdown.clone();
    let task = tokio::spawn(prepared.serve(async move { stop.cancelled().await }));
    Served { addr, shutdown, task }
}

pub struct SseReader {
    response: reqwest::Response,
    buffer: String,
}

impl SseReader {
    pub async fn open(served: &Served, signals: Value) -> Self {
        let request = reqwest::Client::new().get(served.url("/stream")).query(&[("datastar", signals.to_string())]);
        let response = tokio::time::timeout(WAIT, request.send()).await.expect("stream opens in time").expect("send");
        assert_eq!(response.status(), 200);
        Self { response, buffer: String::new() }
    }

    pub async fn next_frame(&mut self) -> String {
        loop {
            if let Some(end) = self.buffer.find(SSE_ENDING) {
                return self.buffer.drain(..end + SSE_ENDING.len()).collect();
            }
            let chunk = self.response.chunk().await.expect("read").expect("stream stays open");
            self.buffer.push_str(&String::from_utf8_lossy(&chunk));
        }
    }

    /// The first frame containing `needle`; fails after `WAIT` in total, listing the frames it saw.
    pub async fn until(&mut self, needle: &str) -> String {
        self.until_where(&format!("{needle:?}"), |frame| frame.contains(needle)).await
    }

    /// The first frame for which `accept` holds; `what` names it in the failure message.
    pub async fn until_where(&mut self, what: &str, accept: impl Fn(&str) -> bool) -> String {
        let mut seen = Vec::new();
        let found = tokio::time::timeout(WAIT, async {
            loop {
                let frame = self.next_frame().await;
                if accept(&frame) {
                    return frame;
                }
                seen.push(frame);
            }
        })
        .await;
        found.unwrap_or_else(|_| panic!("no frame matched {what} within {WAIT:?}; saw {seen:#?}"))
    }

    /// The first frame holding the element `element_id` with `text` inside it, so an unrelated
    /// frame that merely mentions the text cannot satisfy the wait.
    pub async fn until_element_has(&mut self, element_id: &str, text: &str) -> String {
        self.until_where(&format!("element {element_id} containing {text:?}"), |frame| {
            element_has(frame, element_id, text)
        })
        .await
    }

    /// Reads until the server closes the stream.
    pub async fn drain(&mut self) {
        let ended =
            tokio::time::timeout(WAIT, async { while self.response.chunk().await.expect("read").is_some() {} }).await;
        assert!(ended.is_ok(), "the stream did not end after shutdown");
    }
}

#[derive(Clone)]
pub struct Recorder(mpsc::UnboundedSender<()>);

impl ClientHandler for Recorder {
    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        // The receiver lives as long as the agent; a send fails only while it is being dropped.
        let _ = self.0.send(());
    }
}

pub struct Agent {
    pub client: RunningService<RoleClient, Recorder>,
    pub list_changes: mpsc::UnboundedReceiver<()>,
}

pub fn object(value: Value) -> JsonObject {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

pub fn text_of(result: &CallToolResult) -> String {
    result.content[0].as_text().expect("text content").text.clone()
}

impl Agent {
    pub async fn connect(served: &Served) -> Self {
        let (sender, list_changes) = mpsc::unbounded_channel();
        let recorder = Recorder(sender);
        let transport = StreamableHttpClientTransport::from_uri(served.url("/mcp"));
        let client =
            tokio::time::timeout(WAIT, recorder.serve(transport)).await.expect("handshake in time").expect("client");
        Self { client, list_changes }
    }

    pub async fn call(&self, name: &'static str, args: Value) -> CallToolResult {
        let params = CallToolRequestParams::new(name).with_arguments(object(args));
        tokio::time::timeout(WAIT, self.client.call_tool(params))
            .await
            .unwrap_or_else(|_| panic!("{name} timed out"))
            .unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    pub async fn ok(&self, name: &'static str, args: Value) -> String {
        let result = self.call(name, args).await;
        assert_eq!(result.is_error, Some(false), "{name}: {}", text_of(&result));
        text_of(&result)
    }

    pub async fn ok_json(&self, name: &'static str, args: Value) -> Value {
        serde_json::from_str(&self.ok(name, args).await).expect("tool result is JSON")
    }

    /// Ends the session and waits for its tasks.
    pub async fn close(self) {
        tokio::time::timeout(WAIT, self.client.cancel()).await.expect("client closes in time").expect("client join");
    }

    pub async fn layer_state(&self, name: &str) -> String {
        let layers = self.ok_json("list_layers", json!({})).await;
        let layer = layers["layers"].as_array().expect("layers").iter().find(|l| l["name"] == name);
        layer.unwrap_or_else(|| panic!("layer {name} is not listed: {layers}"))["state"]
            .as_str()
            .expect("state")
            .to_owned()
    }

    pub async fn error_code(&self, name: &'static str) -> String {
        self.error_code_with(name, json!({})).await
    }

    pub async fn error_code_with(&self, name: &'static str, args: Value) -> String {
        let result = self.call(name, args).await;
        assert_eq!(result.is_error, Some(true), "{name} should be refused");
        let body: Value = serde_json::from_str(&text_of(&result)).expect("envelope is JSON");
        assert!(body["error"]["message"].is_string(), "{body}");
        body["error"]["code"].as_str().expect("code").to_owned()
    }

    pub async fn tool_names(&self) -> BTreeSet<String> {
        let tools = tokio::time::timeout(WAIT, self.client.list_all_tools())
            .await
            .expect("list_tools in time")
            .expect("list_tools");
        tools.into_iter().map(|tool| tool.name.into_owned()).collect()
    }

    pub async fn lifecycle_tools(&self) -> BTreeSet<String> {
        let lifecycle: BTreeSet<&str> = LifecycleEvent::ALL.into_iter().map(LifecycleEvent::as_str).collect();
        self.tool_names().await.into_iter().filter(|name| lifecycle.contains(name.as_str())).collect()
    }
}

/// The `class` attribute of the element with `element_id` in an SVG fragment, as tokens.
pub fn class_of<'a>(html: &'a str, element_id: &str) -> Vec<&'a str> {
    let marker = format!(r#"id="{element_id}""#);
    let at = html.find(&marker).unwrap_or_else(|| panic!("{element_id} is not in {html}"));
    let tag = &html[at..html[at..].find('>').map_or(html.len(), |end| at + end)];
    let start = tag.find(r#"class=""#).unwrap_or_else(|| panic!("{element_id} has no class: {tag}")) + 7;
    let end = start + tag[start..].find('"').expect("class is closed");
    tag[start..end].split_whitespace().collect()
}

pub async fn new_id(agent: &Agent) -> String {
    agent.ok_json("new_id", json!({})).await["id"].as_str().expect("id").to_owned()
}

/// A git command pinned away from the machine's own git configuration.
pub fn git_command(repo: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    command
}

/// Whether `text` appears in the element `element_id` of an SVG fragment: between its opening
/// tag and the next node element, which holds for the childless nodes the tests use.
pub fn element_has(html: &str, element_id: &str, text: &str) -> bool {
    let marker = format!(r#"id="{element_id}""#);
    let Some(at) = html.find(&marker) else {
        return false;
    };
    let body = &html[at + marker.len()..];
    let end = body.find(r#"id="n-"#).unwrap_or(body.len());
    body[..end].contains(text)
}
