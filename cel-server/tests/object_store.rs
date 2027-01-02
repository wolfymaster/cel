//! The server over a model kept in an object-store bucket (the in-process S3 test server): the page
//! header names the store, its location and how it stands, `--fetch-interval` brings in what another
//! developer pushed without pushing anything itself, and the flags that need the project's own
//! `.cel/` are refused. The server runs as a child process because the bucket's credentials come
//! from its environment.

mod common;
#[allow(dead_code, reason = "each test binary uses a different subset of the test server")]
#[path = "../../cel-app/tests/common/s3_server.rs"]
mod s3_server;

use std::ffi::OsString;
use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use cel_app::{
    AppConfig, BranchName, ConflictDesk, Expected, GitRepo, NarrationLimits, RepoConfig, RepoWatcher, Serial, Services,
    StateMeta, StoreConfig, StoreEnv, StoreRegistry, StoreSpec, StoredModel, SyncSettings, Syncer, SystemClock,
    WriteRequest, load_store_choice,
};
use cel_core::{Cel, Conventions, ExtractSettings, Manifest, Model, Project, RuleDef, Vocabulary, serialize_cel};
use cel_rules::EngineRegistry;
use cel_server::{Cli, LayoutConfig, ServerConfig, ServerState, StreamConfig};
use clap::Parser;
use common::{WAIT, base_model, node, serve_state};
use s3_server::S3Server;
use serde_json::{Value, json};

const BUCKET: &str = "cel-models";
const KEY_ID: &str = "AKIADISTINCTIVEKEYID";
/// The server process signs with its own key id, so the bucket's log tells its requests from the publisher's.
const SERVER_KEY_ID: &str = "AKIASERVERPROCESSKEY";
const SECRET: &str = "distinctive-secret-access-key";
/// Seconds between the served project's fetches.
const FETCH_SECONDS: &str = "1";

fn spec_for(server: &S3Server) -> String {
    format!("object-store:s3://{BUCKET}/models?endpoint={}&path_style=true&allow_http=true", server.endpoint())
}

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

/// A repository with one commit and an origin, so each project has an identity of its own.
fn project(origin: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    git(dir.path(), &["init", "-q", "-b", "main"]);
    fs::write(dir.path().join("a.txt"), "x").expect("write");
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "-q", "-m", "code"]);
    git(dir.path(), &["remote", "add", "origin", origin]);
    dir
}

fn files_of(model: Model) -> cel_app::CelFiles {
    let project = Project { name: "demo".to_owned(), description: String::new(), default_branch: None };
    let manifest = Manifest::new(project, Vocabulary::default(), Conventions::default(), ExtractSettings::default())
        .expect("manifest");
    serialize_cel(&Cel { model, manifest: Some(manifest), guide: None, rules: Default::default() }).expect("serialize")
}

/// Another developer: publishes models to the bucket through the library.
struct Publisher {
    store: std::sync::Arc<dyn cel_app::ModelStore>,
    services: Services,
    repo: GitRepo,
    _home: tempfile::TempDir,
    _project: tempfile::TempDir,
}

impl Publisher {
    fn new(spec: &str) -> Self {
        let project = project("https://example.com/publisher.git");
        let home = tempfile::tempdir().expect("temp dir");
        let env = StoreEnv {
            config_home: Some(home.path().to_path_buf()),
            data_home: Some(home.path().to_path_buf()),
            home: Some(home.path().to_path_buf()),
            user: None,
        };
        let services = Services::system().expect("services").with_env(|name| match name {
            "AWS_ACCESS_KEY_ID" => Some(OsString::from(KEY_ID)),
            "AWS_SECRET_ACCESS_KEY" => Some(OsString::from(SECRET)),
            _ => None,
        });
        let repo = GitRepo::new(project.path(), &AppConfig::default(), &RepoConfig::default()).expect("project");
        let spec: StoreSpec = spec.parse().expect("spec");
        let resolved = load_store_choice(Some(&spec), &repo, &env).expect("choice");
        let store = StoreRegistry::builtin()
            .open(&resolved.spec, repo.clone(), resolved.working_copy, StoreConfig::default(), services.clone())
            .expect("store");
        Self { store, services, repo, _home: home, _project: project }
    }

    /// Stores `model` as the first model of `branch` and pushes it.
    fn publish(&self, branch: &str, model: Model) {
        let branch = BranchName::new(branch).expect("branch");
        let files = files_of(model);
        let meta = StateMeta {
            lineage: self.services.lineage().expect("lineage"),
            serial: Serial::FIRST,
            describes: Vec::new(),
        };
        self.store
            .write(&WriteRequest {
                branch: &branch,
                files: &files,
                meta: Some(&meta),
                expected: &Expected::Absent,
                merged_from: None,
                when_ms: self.services.now_millis(),
            })
            .expect("write");
        let stored =
            self.store.read(&cel_app::ModelAt::Working { branch: &branch }).expect("read").expect("a stored model");
        self.store.remote().expect("a remote").push(&branch, &stored, None).expect("push");
    }

    /// The stored model of `main`.
    fn model(&self) -> StoredModel {
        let main = BranchName::new("main").expect("branch");
        self.store.read(&cel_app::ModelAt::Working { branch: &main }).expect("read").expect("a model")
    }

    fn edit(&self, change: impl FnOnce(&mut Cel)) {
        let stored = self.model();
        let mut cel = cel_core::deserialize_cel(&stored.files).expect("load").cel;
        change(&mut cel);
        let mut meta = stored.meta.expect("meta");
        meta.serial = meta.serial.next().expect("serial");
        self.store
            .write(&WriteRequest {
                branch: &BranchName::new("main").expect("branch"),
                files: &serialize_cel(&cel).expect("serialize"),
                meta: Some(&meta),
                expected: &Expected::At(stored.revision),
                merged_from: None,
                when_ms: self.services.now_millis(),
            })
            .expect("write");
    }

    fn rename_api(&self, name: &str) {
        self.edit(|cel| cel.model.nodes.get_mut(&common::id("api")).expect("node").name = name.to_owned());
    }

    fn sync(&self) {
        let (config, engines) = (StoreConfig::default(), EngineRegistry::with_defaults().expect("engines"));
        let limits = NarrationLimits::default();
        Syncer::new(&*self.store, &self.repo, &self.services, &config, &engines, &limits, "test")
            .sync_all()
            .expect("sync");
    }

    fn conflicts(&self) -> ConflictDesk {
        let settings = SyncSettings {
            services: self.services.clone(),
            config: StoreConfig::default(),
            narration: NarrationLimits::default(),
            owner: "test".to_owned(),
            branch: None,
        };
        let clock = SystemClock::new().expect("clock");
        let watcher = RepoWatcher::new(self.repo.clone(), self.store.clone(), RepoConfig::default(), clock);
        watcher.expect("watcher").with_sync(settings).expect("sync").conflicts().expect("a remote")
    }
}

/// A `cel-server` child process serving `project` over the bucket, killed when dropped.
struct ServerProcess {
    child: Child,
    port: u16,
    _home: tempfile::TempDir,
}

impl ServerProcess {
    fn start(project: &Path, spec: &str, extra: &[&str]) -> Self {
        let project = project.to_str().expect("utf8");
        Self::start_with(&[&["--project", project, "--store", spec], extra].concat())
    }

    fn start_with(args: &[&str]) -> Self {
        let port = TcpListener::bind("127.0.0.1:0").expect("bind").local_addr().expect("addr").port();
        let home = tempfile::tempdir().expect("temp dir");
        let mut command = Command::new(env!("CARGO_BIN_EXE_cel-server"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("AWS_") {
                command.env_remove(&name);
            }
        }
        let child = command
            .args(["--bind", &format!("127.0.0.1:{port}"), "--poll-interval", "1"])
            .args(args)
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env("XDG_DATA_HOME", home.path())
            .env("AWS_ACCESS_KEY_ID", SERVER_KEY_ID)
            .env("AWS_SECRET_ACCESS_KEY", SECRET)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn cel-server");
        Self { child, port, _home: home }
    }

    async fn page(&self) -> Option<String> {
        reqwest::get(format!("http://127.0.0.1:{}/", self.port)).await.ok()?.text().await.ok()
    }

    /// Calls the MCP tools `calls` names, in one session of their own; returns what each answered.
    async fn mcp(&self, calls: &[(&str, Value)]) -> Vec<Value> {
        let client = reqwest::Client::new();
        let post = |body: Value, session: Option<&str>| {
            let request = client
                .post(format!("http://127.0.0.1:{}/mcp", self.port))
                .header("accept", "application/json, text/event-stream")
                .json(&body);
            match session {
                Some(id) => request.header("mcp-session-id", id),
                None => request,
            }
        };
        let hello = json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26", "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"},
            },
        });
        let opened = post(hello, None).send().await.expect("initialize");
        let session = opened.headers()["mcp-session-id"].to_str().expect("ascii").to_owned();
        let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        post(ready, Some(&session)).send().await.expect("initialized");
        let mut answers = Vec::new();
        for (tool, arguments) in calls {
            let call = json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": tool, "arguments": arguments},
            });
            let answer = post(call, Some(&session)).send().await.expect("call").text().await.expect("text");
            let message = answer.lines().filter_map(|line| line.strip_prefix("data: ")).next_back();
            let message: Value = serde_json::from_str(message.unwrap_or_default())
                .unwrap_or_else(|_| panic!("{tool} was answered with: {answer}"));
            let result = &message["result"];
            assert!(result["isError"] != true && !result.is_null(), "{tool}: {answer}");
            let text = result["content"][0]["text"].as_str().expect("text content");
            answers.push(serde_json::from_str(text).unwrap_or_else(|_| Value::from(text)));
        }
        answers
    }

    /// Asks the server to stop, as a service manager does, and waits until it has.
    fn stop(&mut self) {
        let pid = self.child.id().to_string();
        assert!(Command::new("kill").args(["-TERM", &pid]).status().expect("kill runs").success());
        assert!(self.child.wait().expect("wait").success(), "a clean stop");
    }

    /// Polls the page until `done` accepts it, for at most `WAIT`; returns that page.
    async fn page_when(&mut self, what: &str, done: impl Fn(&str) -> bool) -> String {
        let deadline = tokio::time::Instant::now() + WAIT * 4;
        loop {
            if let Some(page) = self.page().await.filter(|page| done(page)) {
                return page;
            }
            assert!(self.child.try_wait().expect("wait").is_none(), "the server exited while waiting for {what}");
            assert!(tokio::time::Instant::now() < deadline, "never saw {what}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn test_object_store_server_header_names_the_store_and_a_fetch_brings_in_a_pushed_branch() {
    let bucket = S3Server::start(BUCKET).expect("s3 server");
    let spec = spec_for(&bucket);
    let publisher = Publisher::new(&spec);
    publisher.publish("main", base_model());

    let served = project("https://example.com/served.git");
    git(served.path(), &["branch", "feature"]);
    let mut server = ServerProcess::start(served.path(), &spec, &["--fetch-interval", FETCH_SECONDS]);
    let page = server.page_when("the store in the header", |page| page.contains(r#"<span id="store""#)).await;
    assert!(page.contains("object-store s3://cel-models/models"), "{page}");
    assert!(!page.contains(KEY_ID) && !page.contains(SECRET) && !page.contains("endpoint="), "{page}");
    assert!(!page.contains("includes(&quot;feature&quot;)"), "nothing pushed yet");

    let mut changed = base_model();
    let extra = node("cache", None, &["area:core"]);
    changed.nodes.insert(extra.id.clone(), extra);
    publisher.publish("feature", changed);
    server.page_when("the pushed branch as a layer", |page| page.contains("includes(&quot;feature&quot;)")).await;

    let page = server.page().await.expect("page");
    assert!(page.contains("in sync"), "the header says how the store stands: {page}");
    let by_server = |signing: &s3_server::Signing| {
        signing.authorization.as_deref().is_some_and(|header| header.contains(SERVER_KEY_ID))
    };
    let (requests, signings) = (bucket.requests(), bucket.signings());
    assert_eq!(requests.len(), signings.len());
    let server_requests: Vec<&String> =
        requests.iter().zip(&signings).filter(|(_, signing)| by_server(signing)).map(|(request, _)| request).collect();
    assert!(server_requests.iter().any(|request| request.starts_with("GET ")), "the server did read: {requests:?}");
    // A fetch takes the branch lock, and the first write probes the conditions; nothing else is written.
    let unexpected: Vec<&&String> = server_requests
        .iter()
        .filter(|request| !request.starts_with("GET ") && !request.starts_with("HEAD "))
        .filter(|request| ["probe/", "locks/"].iter().all(|dir| !request.contains(&format!("/{BUCKET}/models/{dir}"))))
        .collect();
    assert!(unexpected.is_empty(), "the server pushed nothing: {unexpected:?}");
}

#[tokio::test]
async fn test_conflicts_page_shows_both_versions_and_settles_with_the_one_picked() {
    let bucket = S3Server::start(BUCKET).expect("s3 server");
    let spec = spec_for(&bucket);
    let (teammate, here) = (Publisher::new(&spec), Publisher::new(&spec));
    teammate.publish("main", base_model());
    teammate.sync();
    here.sync();
    teammate.rename_api("api <b>by a teammate</b>");
    teammate.sync();
    here.rename_api("api from here");
    here.sync();

    let desk = here.conflicts();
    let state = ServerState::new(common::app_with_base(), LayoutConfig::default(), StreamConfig::default())
        .expect("state")
        .with_conflicts(desk.clone());
    let served = serve_state(state).await;
    let page = reqwest::get(served.url("/conflicts")).await.expect("page").text().await.expect("text");
    assert!(
        page.contains("node:api") && page.contains("<mark>  &quot;name&quot;: &quot;api from here&quot;"),
        "{page}"
    );
    assert!(page.contains("api &lt;b&gt;by a teammate&lt;/b&gt;") && !page.contains("<b>by a"), "{page}");

    // The address the page's own button posts to.
    let theirs = page.split("@post(&#39;").find(|rest| rest.contains("keep=theirs")).expect("a button");
    let url = served.url(&theirs[..theirs.find("&#39;").expect("end")].replace("&amp;", "&"));
    let client = reqwest::Client::new();
    let bare = client.post(&url).send().await.expect("post");
    assert_eq!(bare.status(), 400, "a form of another site cannot settle");
    assert_eq!(desk.open().expect("list").len(), 1);

    let stale = url.replace("&seen=", "&seen=0");
    let refused = client.post(stale).json(&json!({})).send().await.expect("post").text().await.expect("text");
    assert!(refused.contains("look again") && refused.contains("node:api"), "{refused}");
    let settled = client.post(&url).json(&json!({})).send().await.expect("post").text().await.expect("text");
    assert!(settled.contains("No conflicts"), "{settled}");
    assert!(desk.open().expect("list").is_empty());
    let unknown = url.replace("keep=theirs", "keep=both");
    assert_eq!(client.post(unknown).json(&json!({})).send().await.expect("post").status(), 400);
}

#[tokio::test]
async fn test_object_store_server_with_sync_sends_the_last_changes_when_it_stops() {
    let bucket = S3Server::start(BUCKET).expect("s3 server");
    let spec = spec_for(&bucket);
    Publisher::new(&spec).publish("main", base_model());
    let served = project("https://example.com/served.git");
    let mut server = ServerProcess::start(served.path(), &spec, &["--sync", "--fetch-interval", "3600"]);
    server.page_when("the store in the header", |page| page.contains("in sync")).await;

    server.mcp(&[("create_plan", json!({"name": "work", "title": "Work"}))]).await;
    let plan = "models/plans/work.json";
    server.stop();
    let sent = bucket.object(plan).unwrap_or_else(|| panic!("the plan was sent: {:?}", bucket.keys()));
    assert!(String::from_utf8_lossy(&sent).contains("Work"));
}

/// Everything a project keeps, as an agent reads it, without what a server counts for itself.
async fn whole_project(server: &ServerProcess) -> Vec<Value> {
    let reads = [
        ("diagram", json!({})),
        ("diagram", json!({"layers": ["idea"]})),
        ("check_rules", json!({})),
        ("list_layers", json!({})),
        ("list_annotations", json!({"layer": "idea"})),
        ("list_plans", json!({})),
        ("get_plan", json!({"name": "work"})),
        ("list_releases", json!({})),
        ("get_release", json!({"name": "v1"})),
    ];
    let mut answers = server.mcp(&reads).await;
    for layer in answers[3]["layers"].as_array_mut().expect("layers") {
        layer.as_object_mut().expect("a layer").remove("version").expect("a version");
    }
    answers
}

#[tokio::test]
async fn test_an_empty_server_gets_the_whole_project_back_from_the_bucket() {
    let bucket = S3Server::start(BUCKET).expect("s3 server");
    let spec = spec_for(&bucket);
    let author = Publisher::new(&spec);
    author.publish("main", base_model());
    author.sync();
    let rule = json!({
        "format": 1, "name": "db-is-private", "engine": "predicate", "severity": "must",
        "message": "only the handler may call the database",
        "spec": {"kind": "edge-filter", "unless": [], "when": [{"edge_kind": "calls", "dst_under": "db"}]},
    });
    let rule = RuleDef::from_json("db-is-private.json", &rule.to_string()).expect("rule");
    author.edit(|cel| {
        cel.guide = Some("Read me first".to_owned());
        cel.rules.insert(rule.name().clone(), rule);
    });
    author.sync();

    let origin = "https://example.com/served.git";
    let first = project(origin);
    let mut server = ServerProcess::start(first.path(), &spec, &["--sync"]);
    server.page_when("the model", |page| page.contains("in sync")).await;
    let cache = serde_json::to_value(node("cache", None, &[])).expect("node");
    let task = json!([
        {"op": "add_node", "id": "build", "title": "Build it"},
        {"op": "remove_edge", "from": "start", "to": "complete"},
        {"op": "add_edge", "from": "start", "to": "build"},
        {"op": "add_edge", "from": "build", "to": "complete"},
    ]);
    let made = [
        ("create_or_select", json!({"name": "idea"})),
        ("apply_ops", json!({"ops": [{"op": "add_node", "node": cache}]})),
        ("set_layer_description", json!({"text": "Adds a cache", "author": "a"})),
        (
            "annotate",
            json!({"anchor": {"type": "node", "id": "cache"}, "kind": "note", "severity": "info", "text": "Keep it small"}),
        ),
        ("create_release", json!({"name": "v1", "title": "First"})),
        ("create_plan", json!({"name": "work", "title": "Work", "release": "v1"})),
        ("update_plan", json!({"name": "work", "ops": task})),
        ("plan_chat", json!({"name": "work", "say": "Shall I start?"})),
    ];
    server.mcp(&made).await;
    let before = whole_project(&server).await;
    server.stop();
    drop((server, first));

    let second = project(origin);
    let mut server = ServerProcess::start(second.path(), &spec, &["--sync"]);
    server.page_when("the model", |page| page.contains("in sync")).await;
    let after = whole_project(&server).await;
    assert_eq!(after, before);
    let told = Value::from(after).to_string();
    for text in ["db-is-private", "cache name", "Keep it small", "Adds a cache", "Build it", "First"] {
        assert!(told.contains(text), "{text} is missing from {told}");
    }
    let chat = reqwest::get(format!("http://127.0.0.1:{}/plans/work", server.port)).await.expect("the plan's page");
    assert!(chat.text().await.expect("text").contains("Shall I start?"), "the chat came back");
    server.stop();

    // The guide and the rule files are in the model itself, which no tool prints whole.
    let reader = Publisher::new(&spec);
    reader.sync();
    assert_eq!(reader.model().content, author.model().content);
}

#[tokio::test]
async fn test_object_store_server_with_sync_starts_and_stops_while_the_bucket_does_not_answer() {
    let bucket = S3Server::start(BUCKET).expect("s3 server");
    let spec = spec_for(&bucket);
    bucket.delay_responses(Duration::from_secs(300));
    let served = project("https://example.com/served.git");
    let mut server = ServerProcess::start(served.path(), &spec, &["--sync"]);
    server.page_when("a page", |page| page.contains(r#"<span id="store""#)).await;
    let deadline = tokio::time::Instant::now() + WAIT * 4;
    while bucket.request_count() == 0 {
        assert!(tokio::time::Instant::now() < deadline, "never asked the bucket");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    server.stop();
}

#[tokio::test]
async fn test_object_store_server_refuses_the_flags_that_need_the_projects_own_model() {
    let bucket = S3Server::start(BUCKET).expect("s3 server");
    let spec = spec_for(&bucket);
    let served = project("https://example.com/served.git");
    let home = tempfile::tempdir().expect("temp dir");
    let env = StoreEnv {
        config_home: Some(home.path().to_path_buf()),
        data_home: Some(home.path().to_path_buf()),
        home: Some(home.path().to_path_buf()),
        user: None,
    };
    for flag in ["--include-working-tree", "--include-worktrees"] {
        let cli = Cli::try_parse_from([
            "cel-server",
            "--project",
            served.path().to_str().expect("utf8"),
            "--store",
            &spec,
            flag,
        ])
        .expect("cli parses");
        let config = ServerConfig::from_cli(cli, env.clone()).expect("config validates");
        let refused = cel_server::prepare(&config).await.err().expect("refused");
        assert!(matches!(refused, cel_server::Error::FlagNeedsInRepo { .. }), "{flag}: {refused}");
        let said = refused.to_string();
        assert!(said.contains(flag) && said.contains("object-store"), "{said}");
        assert!(!said.contains(KEY_ID) && !said.contains(SECRET), "{said}");
    }
    assert_eq!(bucket.request_count(), 0, "refusing sends nothing: {:?}", bucket.requests());
}

#[tokio::test]
async fn test_an_agent_lists_a_conflict_and_settles_it_through_the_servers_own_endpoint() {
    let bucket = S3Server::start(BUCKET).expect("s3 server");
    let spec = spec_for(&bucket);
    let teammate = Publisher::new(&spec);
    teammate.publish("main", base_model());
    teammate.sync();

    let served = project("https://example.com/served.git");
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("projects.toml");
    let mut registry = cel_app::ProjectRegistry::default();
    let entry = cel_app::ProjectEntry {
        name: "shop".to_owned(),
        path: served.path().to_path_buf(),
        repo: None,
        store: Some(spec.clone()),
        push: None,
    };
    registry.add(entry).expect("add");
    registry.save(&file).expect("save");
    let mut server = ServerProcess::start_with(&[
        "--registry",
        file.to_str().expect("utf8"),
        "--fetch-interval",
        "3600",
        "--sync",
        "--layer-store",
        "store",
    ]);
    server.page_when("the model", |page| page.contains("in sync")).await;

    // Both sides rename the same node before the server fetches again; the server's rename arrives by promoting a layer.
    teammate.rename_api("api by a teammate");
    let renamed = json!({"op": "update_node", "id": "api", "patch": {"name": "api from here"}});
    server
        .mcp(&[
            ("use_project", json!({"name": "shop"})),
            ("create_layer", json!({"name": "rename"})),
            ("apply_ops", json!({"ops": [renamed]})),
        ])
        .await;
    teammate.sync();
    server.mcp(&[("promote_layer", json!({"project": "shop", "layer": "rename"}))]).await;
    let ask = [("sync_project", json!({"project": "shop"})), ("list_conflicts", json!({"project": "shop"}))];
    let deadline = tokio::time::Instant::now() + WAIT * 4;
    let conflict = loop {
        let listed = server.mcp(&ask).await.remove(1);
        if listed["total"] == 1 {
            break listed["conflicts"][0].clone();
        }
        assert!(tokio::time::Instant::now() < deadline, "no conflict: {listed}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!((&conflict["target"], &conflict["ours"]), (&json!("node:api"), &json!("modified")), "{conflict}");
    assert!(conflict["our_version"].as_str().is_some_and(|v| v.contains("api from here")), "{conflict}");
    assert!(conflict["their_version"].as_str().is_some_and(|v| v.contains("api by a teammate")), "{conflict}");

    let keep = json!({
        "project": "shop", "branch": conflict["branch"], "target": conflict["target"],
        "keep": "theirs", "seen": conflict["seen"],
    });
    let left = server.mcp(&[("settle_conflict", keep)]).await.remove(0);
    assert_eq!(left["total"], 0, "{left}");
    let deadline = tokio::time::Instant::now() + WAIT * 4;
    loop {
        let listing = server.mcp(&[("list_projects", json!({}))]).await.remove(0);
        let sync = &listing["projects"][0]["sync"];
        if sync["state"] == "in-sync" && sync["conflicts"] == false {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "never in sync: {listing}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    server.stop();
}
