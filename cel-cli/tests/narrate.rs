//! The narration commands against a real server on an ephemeral port, through the built binary.

use std::collections::BTreeMap;
use std::io::Write;
use std::net::{SocketAddr, TcpListener};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use cel_app::{App, AppConfig, InMemoryLayerStore, NeverMerged, OsEntropy, SourceSpec, SystemClock};
use cel_core::{Id, Kind, Model, Node};
use cel_server::{LayoutConfig, ModelSource, ServerConfig, ServerState, StreamConfig};
use serde_json::Value;

const LAYER: &str = "feat/x";
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

/// A server on its own thread and runtime, stopped on drop.
struct Server {
    addr: SocketAddr,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn start() -> Self {
        let (ready, addr_rx) = std::sync::mpsc::channel();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            runtime.block_on(async move {
                let app = App::new(
                    Arc::new(InMemoryLayerStore::new()),
                    Arc::new(NeverMerged),
                    SystemClock::new().expect("clock"),
                    OsEntropy::new().expect("entropy"),
                    AppConfig::default(),
                )
                .expect("app");
                let mut base = Model::new();
                let api = Id::new("api").expect("id");
                base.nodes.insert(
                    api.clone(),
                    Node {
                        id: api,
                        kind: Kind::new("service").expect("kind"),
                        name: "api".into(),
                        parent_id: None,
                        tags: Vec::new(),
                        contract: String::new(),
                        code_refs: Vec::new(),
                        notes: String::new(),
                        props: BTreeMap::new(),
                    },
                );
                app.set_base(base).expect("base");
                app.create_layer(LAYER).expect("layer");
                app.create_plan("p", "P", "").expect("plan");
                let app = Arc::new(app);
                let state =
                    ServerState::new(app.clone(), LayoutConfig::default(), StreamConfig::default()).expect("state");
                let shutdown = state.shutdown_token();
                let listener = cel_server::bind("127.0.0.1:0".parse().expect("addr")).await.expect("bind");
                let addr = listener.local_addr().expect("local addr");
                let config = ServerConfig {
                    source: ModelSource::Fixed { base: SourceSpec::Dir(".".into()), layers: Vec::new() },
                    bind: addr,
                    allowed_hosts: Vec::new(),
                    shutdown_timeout: SHUTDOWN_WAIT,
                    layout: LayoutConfig::default(),
                    stream: StreamConfig::default(),
                };
                let mcp = cel_server::mcp_service(app, &config, &shutdown);
                ready.send(addr).expect("announce address");
                let router = cel_server::with_mcp(cel_server::router(state), mcp);
                cel_server::serve(
                    listener,
                    router,
                    shutdown,
                    async move {
                        let _ = stopped.await;
                    },
                    SHUTDOWN_WAIT,
                )
                .await
                .expect("serve");
            });
        });
        let addr = addr_rx.recv_timeout(Duration::from_secs(30)).expect("server address");
        Self { addr, stop: Some(stop), thread: Some(thread) }
    }

    fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

fn cel(args: &[&str], stdin: Option<&str>) -> Run {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cel"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cel");
    let mut pipe = child.stdin.take().expect("stdin");
    if let Some(text) = stdin {
        pipe.write_all(text.as_bytes()).expect("write stdin");
    }
    drop(pipe);
    let output = child.wait_with_output().expect("cel output");
    Run {
        code: output.status.code().expect("exit code"),
        stdout: String::from_utf8(output.stdout).expect("utf8"),
        stderr: String::from_utf8(output.stderr).expect("utf8"),
    }
}

#[test]
fn test_narrate_describe_annotate_list_and_resolve_end_to_end() {
    let server = Server::start();
    let url = server.url();
    let with_server = |args: &[&str]| -> Vec<String> {
        args.iter().map(|a| (*a).to_owned()).chain(["--server".to_owned(), url.clone()]).collect()
    };
    let run = |args: &[&str], stdin: Option<&str>| {
        let full = with_server(args);
        let refs: Vec<&str> = full.iter().map(String::as_str).collect();
        cel(&refs, stdin)
    };

    let described = run(&["describe", LAYER, "--author", "ann"], Some("adds the api\nsecond line\n"));
    assert_eq!(described.code, 0, "{}", described.stderr);

    let annotated =
        run(&["annotate", LAYER, "--kind", "risk", "--severity", "must", "--node", "api", "--text", "no auth"], None);
    assert_eq!(annotated.code, 0, "{}", annotated.stderr);
    let id = annotated.stdout.trim().to_owned();
    assert!(!id.is_empty());

    let listed = run(&["annotations", LAYER, "--json"], None);
    assert_eq!(listed.code, 0, "{}", listed.stderr);
    let body: Value = serde_json::from_str(&listed.stdout).expect("json");
    assert_eq!(body["description"]["text"], "adds the api\nsecond line\n");
    assert_eq!(body["description"]["author"], "ann");
    assert_eq!(body["annotations"][0]["id"], id.as_str());
    assert_eq!(body["annotations"][0]["anchor"]["id"], "api");
    assert_eq!(body["annotations"][0]["author"], "cel-cli");

    let table = run(&["annotations", LAYER], None);
    assert_eq!(table.code, 0, "{}", table.stderr);
    assert!(table.stdout.starts_with("description by ann:\n  adds the api\n"), "{}", table.stdout);
    assert!(table.stdout.contains("node:api"), "{}", table.stdout);
    assert!(!table.stdout.contains('\u{1b}'), "{:?}", table.stdout);

    let resolved = run(&["annotation", "resolve", LAYER, &id], None);
    assert_eq!(resolved.code, 0, "{}", resolved.stderr);
    let open = run(&["annotations", LAYER, "--json"], None);
    assert_eq!(serde_json::from_str::<Value>(&open.stdout).expect("json")["annotations"], Value::Array(Vec::new()));
    let all = run(&["annotations", LAYER, "--status", "all", "--json"], None);
    assert_eq!(serde_json::from_str::<Value>(&all.stdout).expect("json")["annotations"][0]["status"], "resolved");

    let reopened = run(&["annotation", "reopen", LAYER, &id, "--author", "bob"], None);
    assert_eq!(reopened.code, 0, "{}", reopened.stderr);
    assert!(reopened.stdout.contains("open"), "{}", reopened.stdout);
    let closed = run(&["annotation", "dismiss", LAYER, &id, "--author", "bob"], None);
    assert!(closed.stdout.contains("dismissed by bob"), "{}", closed.stdout);
}

#[test]
fn test_narrate_refusals_exit_one_and_usage_problems_exit_two() {
    let server = Server::start();
    let url = server.url();
    let cases: [(Vec<&str>, Option<&str>, i32, &str); 6] = [
        (vec!["describe", "ghost", "--text", "x"], None, 1, "unknown_layer"),
        (
            vec!["annotate", LAYER, "--kind", "gap", "--severity", "must", "--node", "nope", "--text", "x"],
            None,
            1,
            "unknown_anchor",
        ),
        (vec!["annotation", "resolve", LAYER, "0123456789abcdef0123456789abcdef"], None, 1, "unknown_annotation"),
        (vec!["describe", LAYER], Some("  \n"), 2, "empty"),
        (vec!["describe", LAYER, "--file", "/nonexistent/note.md"], None, 2, "note.md"),
        (vec!["describe", LAYER, "--text", "x", "--server", "nope"], None, 2, "URL"),
    ];
    for (args, stdin, code, message) in cases {
        let mut full: Vec<&str> = args.clone();
        if !full.contains(&"--server") {
            full.extend(["--server", &url]);
        }
        let run = cel(&full, stdin);
        assert_eq!(run.code, code, "{args:?}: {}", run.stderr);
        assert!(run.stderr.contains(message), "{args:?}: {}", run.stderr);
    }
}

#[test]
fn test_narrate_connection_refused_exits_two() {
    let port = TcpListener::bind("127.0.0.1:0").expect("bind").local_addr().expect("addr").port();
    let url = format!("http://127.0.0.1:{port}/mcp");
    let run = cel(&["annotations", LAYER, "--server", &url], None);
    assert_eq!(run.code, 2, "{}", run.stderr);
    assert!(run.stderr.contains("cannot reach the cel server"), "{}", run.stderr);
}

#[test]
fn test_plans_wait_hears_a_reply_from_a_server() {
    let server = Server::start();
    let url = server.url();
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| cel(&["plans", "wait", "p", "--server", &url], None));
        std::thread::sleep(Duration::from_millis(500));
        assert!(!waiting.is_finished(), "nothing was written yet");
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let page = format!("http://{}/plans/p/messages", server.addr);
        let body = r#"{"chatText": "postgres", "chatNode": ""}"#;
        let post = reqwest::Client::new().post(page).header("content-type", "application/json").body(body);
        assert!(runtime.block_on(post.send()).expect("post").status().is_success());
        let run = waiting.join().expect("wait");
        assert_eq!(run.code, 0, "{}", run.stderr);
        assert!(run.stdout.starts_with("p #1: postgres\n"), "{}", run.stdout);
    });
    let unknown = cel(&["plans", "wait", "nope", "--server", &url], None);
    assert_ne!(unknown.code, 0);
    assert!(unknown.stderr.contains("unknown_plan"), "{}", unknown.stderr);
}
