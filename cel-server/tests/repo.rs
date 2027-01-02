mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use cel_app::{
    AppConfig, BranchName, Expected, GitRepo, Lineage, RepoConfig, Serial, Services, StateMeta, StoreConfig,
    StoreRegistry, StoreSpec, WriteRequest,
};
use cel_core::AreaDef;
use cel_core::{Cel, Conventions, ExtractSettings, Manifest, Model, Project, Vocabulary, serialize_cel};
use cel_server::{Cli, ServerConfig};
use clap::Parser;
use common::*;
use rmcp::model::{CallToolRequestParams, JsonObject};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{ClientHandler, ServiceExt};
use serde_json::{Value, json};

fn write_cel(dir: &Path, model: &Model, core_colour: &str) {
    let cel = dir.join(".cel");
    if cel.exists() {
        fs::remove_dir_all(&cel).expect("clear");
    }
    let project = Project { name: "demo".to_owned(), description: String::new(), default_branch: None };
    let vocabulary = Vocabulary {
        areas: vec![AreaDef { name: "core".to_owned(), color: core_colour.to_owned(), description: String::new() }],
        ..Vocabulary::default()
    };
    let manifest =
        Manifest::new(project, vocabulary, Conventions::default(), ExtractSettings::default()).expect("manifest");
    let files =
        serialize_cel(&Cel { model: model.clone(), manifest: Some(manifest), guide: None, rules: Default::default() })
            .expect("serialize");
    for (path, text) in files {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        fs::write(target, text).expect("write");
    }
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

fn commit_all(repo: &Path, message: &str) {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", message]);
}

/// `main` holds the base with an `area:core` node; branch `feature` adds `cache`.
fn repo_with_feature_branch() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    git(repo.path(), &["init", "-q", "-b", "main"]);
    let base = base_model();
    write_cel(repo.path(), &base, "#112233");
    commit_all(repo.path(), "base");
    git(repo.path(), &["checkout", "-q", "-b", "feature"]);
    let mut changed = base;
    let extra = node("cache", None, &["area:core"]);
    changed.nodes.insert(extra.id.clone(), extra);
    write_cel(repo.path(), &changed, "#112233");
    commit_all(repo.path(), "feature");
    git(repo.path(), &["checkout", "-q", "main"]);
    repo
}

async fn stop(served: Served) {
    served.shutdown.cancel();
    tokio::time::timeout(WAIT, served.task).await.expect("exits in time").expect("join").expect("clean exit");
}

/// Whether the page lists `layer` as a toggle.
async fn page_lists(served: &Served, layer: &str) -> bool {
    let page = reqwest::get(served.url("/")).await.expect("page").text().await.expect("text");
    page.contains(&format!("includes(&quot;{layer}&quot;)"))
}

/// Polls the page until `layer` is listed (or not), for at most `WAIT`; panics otherwise.
async fn wait_for_layer(served: &Served, layer: &str, listed: bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while page_lists(served, layer).await != listed {
        assert!(tokio::time::Instant::now() < deadline, "layer {layer} never became listed={listed}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

async fn serve_repo(repo: &Path, extra_args: &[&str]) -> Served {
    serve_repo_with(&["--repo", repo.to_str().expect("utf8")], extra_args).await
}

async fn serve_repo_with(model: &[&str], extra_args: &[&str]) -> Served {
    let cli = Cli::try_parse_from(
        ["cel-server", "--bind", "127.0.0.1:0", "--poll-interval", "1"]
            .into_iter()
            .chain(model.iter().copied())
            .chain(extra_args.iter().copied()),
    )
    .expect("cli parses");
    let config = ServerConfig::from_cli(cli, cel_app::StoreEnv::default()).expect("config validates");
    let prepared =
        tokio::time::timeout(WAIT, cel_server::prepare(&config)).await.expect("prepares in time").expect("prepares");
    let addr = prepared.local_addr().expect("addr");
    let shutdown = prepared.shutdown_token();
    let stop = shutdown.clone();
    let task = tokio::spawn(prepared.serve(async move { stop.cancelled().await }));
    Served { addr, shutdown, task }
}

#[tokio::test]
async fn test_repo_mode_serves_default_branch_and_lists_branch_layers() {
    let repo = repo_with_feature_branch();
    let served = serve_repo(repo.path(), &[]).await;

    let page = reqwest::get(served.url("/")).await.expect("page").text().await.expect("text");
    assert!(page.contains("includes(&quot;feature&quot;)"), "the branch is a layer: {page}");

    let mut base = SseReader::open(&served, json!({"layers": [], "focus": ""})).await;
    let nodes = base.until(r#"<g id="nodes">"#).await;
    assert!(has_classes(&nodes, "n-db", &["node", "status-unchanged"]), "{nodes}");
    assert!(!nodes.contains("n-cache"), "the default branch has no cache node: {nodes}");

    let mut layered = SseReader::open(&served, json!({"layers": ["feature"], "focus": ""})).await;
    let nodes = layered.until(r#"<g id="nodes">"#).await;
    assert!(has_classes(&nodes, "n-cache", &["node", "status-added", "area-core"]), "{nodes}");

    stop(served).await;
}

#[tokio::test]
async fn test_repo_mode_area_colours_follow_the_base_manifest() {
    let repo = repo_with_feature_branch();
    let served = serve_repo(repo.path(), &[]).await;
    let mut sse = SseReader::open(&served, json!({"layers": [], "focus": ""})).await;
    let style = sse.until(r#"id="area-style""#).await;
    assert!(style.contains(".area-core .body{fill:#112233;"), "declared colour at startup: {style}");

    write_cel(repo.path(), &base_model(), "#445566");
    commit_all(repo.path(), "recolour core");
    let style = sse.until("#445566").await;
    assert!(style.contains(".area-core .body{fill:#445566;"), "colour after the next poll: {style}");

    stop(served).await;
}

#[tokio::test]
async fn test_repo_mode_recovers_after_a_failed_refresh() {
    let repo = repo_with_feature_branch();
    let served = serve_repo(repo.path(), &[]).await;
    wait_for_layer(&served, "feature", true).await;

    let bad = repo.path().join(".cel/nodes/bad.json");
    fs::write(&bad, "{").expect("write");
    commit_all(repo.path(), "break the base");
    git(repo.path(), &["branch", "late", "feature"]);
    // Two polls with the base broken: the model stays as it was and the new branch is not seen.
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    assert!(page_lists(&served, "feature").await && !page_lists(&served, "late").await);

    fs::remove_file(&bad).expect("remove");
    commit_all(repo.path(), "fix the base");
    wait_for_layer(&served, "late", true).await;
    stop(served).await;
}

#[tokio::test]
async fn test_repo_mode_resets_a_view_whose_layer_was_deleted() {
    let repo = repo_with_feature_branch();
    let served = serve_repo(repo.path(), &[]).await;
    let mut sse = SseReader::open(&served, json!({"layers": ["feature"], "focus": ""})).await;
    sse.until(r#"<g id="nodes">"#).await;

    git(repo.path(), &["branch", "-D", "feature"]);
    let reset = sse.until("datastar-patch-signals").await;
    assert!(reset.contains(r#""layers":[]"#), "{reset}");
    wait_for_layer(&served, "feature", false).await;
    stop(served).await;
}

#[tokio::test]
async fn test_repo_mode_working_tree_flag_adds_the_head_layer() {
    let repo = repo_with_feature_branch();
    let mut edited = base_model();
    let extra = node("scratch", None, &[]);
    edited.nodes.insert(extra.id.clone(), extra);
    write_cel(repo.path(), &edited, "#112233");

    let without = serve_repo(repo.path(), &[]).await;
    assert!(!page_lists(&without, "HEAD").await);
    stop(without).await;

    let served = serve_repo(repo.path(), &["--include-working-tree"]).await;
    assert!(page_lists(&served, "HEAD").await);
    let mut sse = SseReader::open(&served, json!({"layers": ["HEAD"], "focus": ""})).await;
    let nodes = sse.until(r#"<g id="nodes">"#).await;
    assert!(has_classes(&nodes, "n-scratch", &["node", "status-added"]), "{nodes}");
    stop(served).await;
}

#[derive(Clone, Default)]
struct Quiet;

impl ClientHandler for Quiet {}

/// Calls the MCP tool `name` on `served` in a fresh session and returns the reply as JSON text.
async fn mcp_session(served: &Served, calls: &[(&'static str, Value)]) -> String {
    let transport = StreamableHttpClientTransport::from_uri(served.url("/mcp"));
    let client = tokio::time::timeout(WAIT, Quiet.serve(transport)).await.expect("handshake in time").expect("client");
    let mut last = String::new();
    for (name, args) in calls {
        let Value::Object(arguments) = args.clone() else {
            panic!("arguments are an object: {args}");
        };
        let arguments: JsonObject = arguments;
        let result = client
            .call_tool(CallToolRequestParams::new(*name).with_arguments(arguments))
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(result.is_error, Some(false), "{name}: {result:?}");
        last = serde_json::to_string(&result.content).expect("content json");
    }
    last
}

#[tokio::test]
async fn test_git_layer_store_keeps_layer_state_across_a_server_restart() {
    let repo = repo_with_feature_branch();
    let served = serve_repo(repo.path(), &["--layer-store", "git"]).await;
    let proposed = mcp_session(
        &served,
        &[
            ("select_layer", json!({"name": "feature"})),
            ("propose", json!({})),
            ("create_layer", json!({"name": "idea"})),
        ],
    )
    .await;
    assert!(proposed.contains("idea"), "{proposed}");
    stop(served).await;

    let served = serve_repo(repo.path(), &["--layer-store", "git"]).await;
    let layers = mcp_session(&served, &[("list_layers", json!({}))]).await;
    assert!(layers.contains(r#"state\":\"proposed"#), "the branch layer is still proposed: {layers}");
    assert!(layers.contains("idea"), "the draft is still there: {layers}");
    stop(served).await;

    let forgetful = serve_repo(repo.path(), &[]).await;
    let layers = mcp_session(&forgetful, &[("list_layers", json!({}))]).await;
    assert!(!layers.contains("proposed") && !layers.contains("idea"), "the memory store starts clean: {layers}");
    stop(forgetful).await;
}

#[tokio::test]
async fn test_fetch_interval_brings_in_branches_pushed_to_origin() {
    let repo = repo_with_feature_branch();
    let bare = tempfile::tempdir().expect("tempdir");
    git(bare.path(), &["init", "-q", "--bare", "-b", "main"]);
    git(repo.path(), &["remote", "add", "origin", bare.path().to_str().expect("utf8")]);
    git(repo.path(), &["push", "-q", "origin", "main"]);
    let teammate = tempfile::tempdir().expect("tempdir");
    let status = Command::new("git").args(["clone", "-q"]).arg(bare.path()).arg(teammate.path()).status().expect("git");
    assert!(status.success());
    let served = serve_repo(repo.path(), &["--include-remote", "--fetch-interval", "1"]).await;
    assert!(!page_lists(&served, "origin/pushed").await);

    let mut model = base_model();
    let extra = node("queue", None, &["area:core"]);
    model.nodes.insert(extra.id.clone(), extra);
    git(teammate.path(), &["checkout", "-q", "-b", "pushed"]);
    write_cel(teammate.path(), &model, "#112233");
    commit_all(teammate.path(), "pushed work");
    git(teammate.path(), &["push", "-q", "origin", "pushed"]);

    wait_for_layer(&served, "origin/pushed", true).await;
    stop(served).await;
}

#[tokio::test]
async fn test_shutdown_cancels_a_fetch_stuck_on_a_slow_remote_and_leaves_no_child() {
    use std::os::unix::fs::PermissionsExt;

    let repo = repo_with_feature_branch();
    let served = serve_repo(repo.path(), &["--fetch-interval", "1"]).await;

    // Point `origin` at a transport that never answers, after startup so the first refresh is not
    // the one that hangs.
    let pid_file = repo.path().join(".git/hang.pid");
    let script = repo.path().join(".git/hang.sh");
    fs::write(&script, format!("#!/bin/sh\necho $$ > {}\nexec sleep 60\n", pid_file.display())).expect("script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
    git(repo.path(), &["remote", "add", "origin", repo.path().to_str().expect("utf8")]);
    git(repo.path(), &["config", "remote.origin.uploadpack", script.to_str().expect("utf8")]);
    let deadline = tokio::time::Instant::now() + WAIT;
    while !pid_file.exists() {
        assert!(tokio::time::Instant::now() < deadline, "the fetch never started");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    stop(served).await;
    let pid = fs::read_to_string(&pid_file).expect("pid").trim().to_owned();
    let gone = |pid: &str| match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat.rsplit(')').next().is_some_and(|rest| rest.trim_start().starts_with('Z')),
        Err(_) => true,
    };
    let deadline = tokio::time::Instant::now() + WAIT;
    while !gone(&pid) {
        assert!(tokio::time::Instant::now() < deadline, "the fetch child {pid} outlived the server");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// A local-dir store at `dir` holding `main` and `feature` models for `repo_with_feature_branch`,
/// whatever the repository's own `.cel/` says.
fn local_dir_models(repo: &Path, dir: &Path) {
    let project = GitRepo::new(repo, &AppConfig::default(), &RepoConfig::default()).expect("project");
    let spec: StoreSpec = format!("local-dir:{}", dir.display()).parse().expect("spec");
    let services = Services::system().expect("services");
    let store =
        StoreRegistry::builtin().open(&spec, project, None, StoreConfig::default(), services.clone()).expect("store");
    let lineage: Lineage = services.lineage().expect("lineage");
    let mut changed = base_model();
    let extra = node("cache", None, &["area:core"]);
    changed.nodes.insert(extra.id.clone(), extra);
    for (name, model) in [("main", base_model()), ("feature", changed)] {
        let manifest = Manifest::new(
            Project { name: "demo".to_owned(), description: String::new(), default_branch: None },
            Vocabulary::default(),
            Conventions::default(),
            ExtractSettings::default(),
        )
        .expect("manifest");
        let files = serialize_cel(&Cel { model, manifest: Some(manifest), guide: None, rules: Default::default() })
            .expect("serialize");
        let meta = StateMeta { lineage: lineage.clone(), serial: Serial::FIRST, describes: Vec::new() };
        store
            .write(&WriteRequest {
                branch: &BranchName::new(name).expect("branch"),
                files: &files,
                meta: Some(&meta),
                expected: &Expected::Absent,
                merged_from: None,
                when_ms: services.now_millis(),
            })
            .expect("write");
    }
}

async fn serve_project(repo: &Path, store_dir: &Path, extra_args: &[&str]) -> Served {
    let store = format!("local-dir:{}", store_dir.display());
    serve_repo_with(&["--project", repo.to_str().expect("utf8"), "--store", &store], extra_args).await
}

#[tokio::test]
async fn test_project_with_a_store_serves_its_models_and_keeps_layer_records_in_the_store() {
    let repo = repo_with_feature_branch();
    // The project's own `.cel/` must not be what is served: remove it everywhere.
    git(repo.path(), &["rm", "-rq", ".cel"]);
    commit_all(repo.path(), "no in-repo model");
    git(repo.path(), &["checkout", "-q", "feature"]);
    git(repo.path(), &["rm", "-rq", "--ignore-unmatch", ".cel"]);
    commit_all(repo.path(), "no in-repo model on feature");
    git(repo.path(), &["checkout", "-q", "main"]);
    let store_dir = tempfile::tempdir().expect("tempdir");
    local_dir_models(repo.path(), store_dir.path());

    let served = serve_project(repo.path(), store_dir.path(), &["--layer-store", "store"]).await;
    let page = reqwest::get(served.url("/")).await.expect("page").text().await.expect("text");
    assert!(page.contains("includes(&quot;feature&quot;)"), "the stored branch model is a layer: {page}");
    assert!(page.contains(r#"<span id="store""#) && page.contains("local-dir"), "the header names the store: {page}");
    let made = mcp_session(&served, &[("create_layer", json!({"name": "idea"}))]).await;
    assert!(made.contains("idea"), "{made}");
    stop(served).await;

    let refs = Command::new("git").arg("-C").arg(repo.path()).args(["for-each-ref", "refs/cel"]).output().expect("git");
    assert!(String::from_utf8_lossy(&refs.stdout).trim().is_empty(), "the project repository got no records");

    let served = serve_project(repo.path(), store_dir.path(), &["--layer-store", "store"]).await;
    let layers = mcp_session(&served, &[("list_layers", json!({}))]).await;
    assert!(layers.contains("idea"), "the draft survived in the store: {layers}");
    stop(served).await;
}

#[tokio::test]
async fn test_checkout_layers_with_another_store_are_a_startup_error() {
    let repo = repo_with_feature_branch();
    let store_dir = tempfile::tempdir().expect("tempdir");
    local_dir_models(repo.path(), store_dir.path());
    let store = format!("local-dir:{}", store_dir.path().display());
    for flag in ["--include-working-tree", "--include-worktrees"] {
        let cli = Cli::try_parse_from([
            "cel-server",
            "--project",
            repo.path().to_str().expect("utf8"),
            "--store",
            &store,
            flag,
        ])
        .expect("cli parses");
        let config = ServerConfig::from_cli(cli, cel_app::StoreEnv::default()).expect("config validates");
        let refused = cel_server::prepare(&config).await.err().expect("refused");
        assert!(matches!(refused, cel_server::Error::FlagNeedsInRepo { .. }), "{flag}: {refused}");
        let said = refused.to_string();
        assert!(said.contains(flag) && said.contains("local-dir"), "{said}");
    }
}

/// Frames until one contains `needle`, all of them, so a test can check what came before it.
async fn frames_until(sse: &mut SseReader, needle: &str) -> Vec<String> {
    let mut seen = Vec::new();
    loop {
        let frame = sse.next_frame().await.unwrap_or_else(|| panic!("stream ended before {needle:?}"));
        let done = frame.contains(needle);
        seen.push(frame);
        if done {
            return seen;
        }
    }
}

#[tokio::test]
async fn test_repo_mode_streams_uncommitted_worktree_edits_and_new_worktrees() {
    let repo = repo_with_feature_branch();
    let trees = tempfile::tempdir().expect("tempdir");
    let feature = trees.path().join("feature");
    git(repo.path(), &["worktree", "add", "-q", feature.to_str().expect("utf8"), "feature"]);
    let served = serve_repo(repo.path(), &["--include-worktrees"]).await;
    let mut sse = SseReader::open(&served, json!({"layers": ["feature"], "focus": ""})).await;
    let opening = frames_until(&mut sse, r#"id="layers""#).await.concat();
    assert!(opening.contains("n-cache") && !opening.contains("uncommitted"), "a clean worktree: {opening}");

    let mut edited = base_model();
    for name in ["cache", "live"] {
        let extra = node(name, None, &["area:core"]);
        edited.nodes.insert(extra.id.clone(), extra);
    }
    let written = std::time::Instant::now();
    write_cel(&feature, &edited, "#112233");
    let frames = frames_until(&mut sse, "n-live").await;
    let latency = written.elapsed();
    let panel = frames_until(&mut sse, r#"id="layers""#).await.concat();
    assert!(panel.contains(r#"<small class="worktree-mark">uncommitted</small>"#), "{panel}");
    assert!(panel.contains(r#"class="layer activity""#), "{panel}");
    assert!(
        !frames.concat().contains("datastar-patch-signals") && !panel.contains("datastar-patch-signals"),
        "the toggled layers stay as they were"
    );
    assert!(latency < std::time::Duration::from_millis(1500), "file write to patch took {latency:?}");
    println!("worktree edit reached the stream in {latency:?}");

    // A hostile directory name and a branch git accepts but a layer name does not.
    let fresh = trees.path().join("<i>fresh");
    git(repo.path(), &["worktree", "add", "-q", "-b", "fresh", fresh.to_str().expect("utf8"), "main"]);
    let hostile = trees.path().join("hostile");
    git(repo.path(), &["worktree", "add", "-q", "-b", "x\"<y>", hostile.to_str().expect("utf8"), "main"]);
    let mut started = base_model();
    let extra = node("started", None, &[]);
    started.nodes.insert(extra.id.clone(), extra);
    write_cel(&fresh, &started, "#112233");
    write_cel(&hostile, &started, "#112233");
    let panel = sse.until("includes(&quot;fresh&quot;)").await;
    assert!(panel.contains("uncommitted"), "{panel}");
    assert!(!panel.contains("<y>") && !panel.contains("&lt;y&gt;"), "the hostile branch is no layer: {panel}");

    let mut fresh_sse = SseReader::open(&served, json!({"layers": ["fresh"], "focus": ""})).await;
    let sidebar = fresh_sse.until(r#"class="worktree-place""#).await;
    assert!(sidebar.contains("/&lt;i&gt;fresh, modified "), "only the last two segments, escaped: {sidebar}");
    assert!(!sidebar.contains("<i>fresh") && !sidebar.contains(trees.path().to_str().expect("utf8")), "{sidebar}");
    stop(served).await;
}

#[tokio::test]
async fn test_a_drafted_layer_is_merged_into_the_diagram_from_the_page_and_by_an_agent() {
    let repo = repo_with_feature_branch();
    let store_dir = tempfile::tempdir().expect("tempdir");
    local_dir_models(repo.path(), store_dir.path());
    let served = serve_project(repo.path(), store_dir.path(), &["--layer-store", "store"]).await;
    let draft = |layer: &'static str, id: &str| {
        let node = json!({"id": id, "kind": "service", "name": id, "parent_id": null, "tags": [], "contract": "", "code_refs": []});
        [("create_layer", json!({"name": layer})), ("apply_ops", json!({"ops": [{"op": "add_node", "node": node}]}))]
    };
    mcp_session(&served, &draft("feat/idea", "queue")).await;

    let mut sse = SseReader::open(&served, json!({"layers": ["feat/idea", "feature"], "focus": ""})).await;
    let page = sse.until("Merge into the diagram").await;
    assert_eq!(page.matches("Merge into the diagram").count(), 1, "a layer read from a branch is not offered: {page}");
    let posted = page.split("@post(&#39;").find(|rest| rest.starts_with("/promote")).expect("a button");
    let url = served.url(&posted[..posted.find("&#39;").expect("end")]);

    let client = reqwest::Client::new();
    let bare = client.post(&url).send().await.expect("post");
    assert_eq!(bare.status(), 400, "a form of another site cannot merge a layer");
    let done = client.post(&url).json(&json!({})).send().await.expect("post");
    assert!(done.status().is_success(), "{done:?}");
    let base = mcp_session(&served, &[("diagram", json!({}))]).await;
    assert!(base.contains("queue"), "{base}");

    let refused = client.post(served.url("/promote?layer=feature")).json(&json!({})).send().await.expect("post");
    let refused = refused.text().await.expect("text");
    assert!(refused.contains("alert(") && refused.contains("read from a branch"), "{refused}");

    let calls = draft("second", "cache2").into_iter().chain([("promote_layer", json!({}))]).collect::<Vec<_>>();
    let promoted = mcp_session(&served, &calls).await;
    assert!(promoted.contains("merged") && promoted.contains("promoted"), "{promoted}");
    let base = mcp_session(&served, &[("diagram", json!({}))]).await;
    assert!(base.contains("queue") && base.contains("cache2"), "{base}");
    stop(served).await;
}

#[tokio::test]
async fn test_a_model_kept_in_the_repository_is_not_the_servers_to_change() {
    let repo = repo_with_feature_branch();
    let served = serve_repo(repo.path(), &[]).await;
    mcp_session(&served, &[("create_layer", json!({"name": "idea"}))]).await;
    let mut sse = SseReader::open(&served, json!({"layers": ["idea"], "focus": ""})).await;
    let page = sse.until("data-layer=\"idea\"").await;
    assert!(!page.contains("Merge into the diagram"), "{page}");
    let refused =
        reqwest::Client::new().post(served.url("/promote?layer=idea")).json(&json!({})).send().await.expect("post");
    let refused = refused.text().await.expect("text");
    assert!(refused.contains("changes with a commit"), "{refused}");
    stop(served).await;
}

/// Lets keys in and serves the repository at `host`, as an ssh server would: the key `reads` may only read.
#[cfg(unix)]
fn fake_ssh(dir: &Path, host: &Path, writes: &Path) -> std::path::PathBuf {
    let script = dir.join("fake-ssh");
    let text = format!(
        "#!/bin/sh\nkey=$(printf '%s\\n' \"$@\" | sed -n 's/^IdentityFile=\"\\(.*\\)\"$/\\1/p' | sed 's/%%/%/g')\n\
         case \"$*\" in *git-receive-pack*) ;; *) exec git upload-pack '{host}';; esac\n\
         if [ -n \"$key\" ] && cmp -s \"$key\" '{writes}'; then exec git receive-pack '{host}'; fi\n\
         echo 'ERROR: The key you are authenticating with has been marked as read only.' >&2\nexit 1\n",
        host = host.display(),
        writes = writes.display(),
    );
    std::fs::write(&script, text).expect("script");
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).expect("chmod");
    script
}

#[cfg(unix)]
#[tokio::test]
async fn test_a_drafted_layer_is_pushed_over_ssh_from_the_page_and_by_an_agent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = repo_with_feature_branch();
    let host = dir.path().join("host.git");
    git(dir.path(), &["clone", "-q", "--bare", repo.path().to_str().expect("utf8"), "host.git"]);
    let hook = host.join("hooks/post-receive");
    std::fs::create_dir_all(host.join("hooks")).expect("mkdir");
    std::fs::write(&hook, "#!/bin/sh\nread old new ref\necho \"https://h.test/new/${ref#refs/heads/}\" >&2\n")
        .expect("hook");
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).expect("chmod");
    git(dir.path(), &["clone", "-q", "host.git", "work"]);
    let work = dir.path().join("work");
    git(&work, &["branch", "-q", "feature", "origin/feature"]);
    let keys = ["reads", "writes"].map(|name| {
        let path = dir.path().join(name);
        let made =
            std::process::Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(&path).status();
        assert!(made.expect("ssh-keygen runs").success());
        std::fs::read_to_string(path).expect("key")
    });
    let ssh = fake_ssh(dir.path(), &host, &dir.path().join("writes"));
    git(&work, &["config", "core.sshCommand", ssh.to_str().expect("utf8")]);
    let data = dir.path().join("data");
    let stored = cel_app::SshKeys::new(data.join("ssh-keys"));
    stored.add("reads", &keys[0], 1).expect("stored");
    let file = dir.path().join("projects.toml");
    let project = format!("[[project]]\nname = \"app\"\npath = \"{}\"\n", work.display());
    std::fs::write(&file, &project).expect("write");
    let model = ["--registry", file.to_str().expect("utf8"), "--data-dir", data.to_str().expect("utf8")];
    let served = serve_repo_with(&model, &["--push-author", "Ada <ada@example.com>"]).await;

    // Nothing is pushed until the registry names an address, which takes effect while the server runs.
    let client = reqwest::Client::new();
    let push = async |layer: &str| {
        let url = served.url(&format!("/p/app/push?layer={layer}"));
        client.post(url).json(&json!({})).send().await.expect("post").text().await.expect("text")
    };
    assert!(push("idea").await.contains("cannot be pushed here"));
    std::fs::write(&file, format!("{project}push = \"git@host.test:acme/app.git\"\n")).expect("write");
    let deadline = tokio::time::Instant::now() + WAIT;
    while !push("idea").await.contains("unknown layer") {
        assert!(tokio::time::Instant::now() < deadline, "the project never restarted");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    let node = json!({"id": "queue", "kind": "service", "name": "queue", "parent_id": null, "tags": [], "contract": "", "code_refs": []});
    mcp_session(
        &served,
        &[
            ("create_layer", json!({"project": "app", "name": "idea"})),
            ("apply_ops", json!({"project": "app", "ops": [{"op": "add_node", "node": node}]})),
        ],
    )
    .await;
    let mut sse =
        SseReader::open_at(&served, "/p/app/stream", json!({"layers": ["idea", "feature"], "focus": ""})).await;
    let page = sse.until("Push as a new branch").await;
    assert_eq!(page.matches("Push as a new branch").count(), 1, "a layer read from a branch is not offered: {page}");
    let posted = page.split("@post(&#39;").find(|rest| rest.starts_with("/p/app/push")).expect("a button");
    let url = served.url(&posted[..posted.find("&#39;").expect("end")]);

    assert_eq!(client.post(&url).send().await.expect("post").status(), 400, "a form of another site cannot push");
    let refused = client.post(&url).json(&json!({})).send().await.expect("post").text().await.expect("text");
    assert!(refused.contains("alert(") && refused.contains("marked as read only"), "{refused}");

    stored.add("writes", &keys[1], 2).expect("stored");
    let done = client.post(&url).json(&json!({})).send().await.expect("post");
    assert!(done.status().is_success(), "{done:?}");
    let page = sse.until("Pushed as").await;
    assert!(page.contains(r#"<a href="https://h.test/new/cel/idea-"#), "{page}");
    let again = mcp_session(&served, &[("push_layer", json!({"project": "app", "layer": "idea"}))]).await;
    assert!(again.contains("cel/idea-") && again.contains("https://h.test/new/"), "{again}");
    let heads = std::process::Command::new("git").arg("-C").arg(&host).args(["branch", "--list", "cel/*"]).output();
    assert_eq!(String::from_utf8_lossy(&heads.expect("git").stdout).lines().count(), 1);
    stop(served).await;
}

#[tokio::test]
async fn test_a_rule_is_previewed_and_saved_from_the_page_and_by_an_agent() {
    let repo = repo_with_feature_branch();
    let store_dir = tempfile::tempdir().expect("tempdir");
    local_dir_models(repo.path(), store_dir.path());
    let served = serve_project(repo.path(), store_dir.path(), &[]).await;
    let get = async |path: &str| reqwest::get(served.url(path)).await.expect("get").text().await.expect("text");
    assert!(get("/rules").await.contains("No architecture rules yet"));
    assert!(get("/new-rule").await.contains(r#"name="when.0.edge_kind""#));

    let client = reqwest::Client::new();
    let send = async |path: &str, extra: &[(&str, &str)]| {
        let rule =
            [("severity", "must"), ("message", "no <b> writes"), ("kind", "edge-filter"), ("when.0.src_under", "api")];
        let form = [&rule[..], extra].concat();
        let request = client.post(served.url(path)).header("datastar-request", "true").form(&form);
        request.send().await.expect("post").text().await.expect("text")
    };
    let fresh = [("new", "1"), ("name", "api-alone")];
    let preview = send("/rule-preview", &fresh).await;
    assert!(preview.starts_with(r#"<div id="rule-editor">"#), "{preview}");
    assert!(preview.contains("Would flag (") && preview.contains("/node/db"), "{preview}");
    assert!(preview.contains("no &lt;b&gt; writes") && !preview.contains("<b>"), "{preview}");
    assert!(preview.contains(r#"name="when.1.edge_kind""#), "an empty group is left to fill in: {preview}");
    assert!(get("/rules").await.contains("No architecture rules yet"), "a preview saves nothing");

    let token = preview.split(r#"name="previewed" value=""#).nth(1).and_then(|rest| rest.split('"').next());
    let token = token.expect("what was previewed").replace("&quot;", "\"").replace("&lt;", "<").replace("&gt;", ">");
    let changed = [&fresh[..], &[("previewed", &*token), ("when.0.edge_kind", "calls")]].concat();
    assert!(send("/rule-save", &changed).await.contains("changed after the preview"));
    assert!(get("/rules").await.contains("No architecture rules yet"), "only what was previewed is saved");
    let saved = send("/rule-save", &[&fresh[..], &[("previewed", &*token)]].concat()).await;
    assert!(saved.contains("<strong>Saved.</strong>") && !saved.contains(r#"name="new""#), "{saved}");
    assert!(send("/rule-preview", &fresh).await.contains("already a rule named api-alone"));
    assert!(send("/rule-preview", &[("new", "1"), ("name", "Not A Name")]).await.contains(r#"role="alert""#));

    assert!(get("/rules?q=API%20writes").await.contains(r#"<a href="/rules/api-alone">api-alone</a>"#));
    assert!(get("/rule-rows?q=nothing").await.contains("0 of 1"));
    let page = get("/rules/api-alone").await;
    assert!(page.contains("Flags now (") && page.contains(r#"value="api""#), "{page}");
    assert_eq!(reqwest::get(served.url("/rules/nope")).await.expect("get").status(), 404);
    let foreign = client.post(served.url("/rule-save")).form(&fresh).send().await.expect("post");
    assert_eq!(foreign.status(), 400, "a form of another site cannot save a rule");

    let args =
        json!({"name": "areas", "severity": "should", "message": "no area", "spec": {"kind": "service-has-area"}});
    let previewed = mcp_session(&served, &[("preview_rule", args.clone())]).await;
    assert!(previewed.contains("violations"), "{previewed}");
    let listed = mcp_session(&served, &[("save_rule", args), ("list_rules", json!({}))]).await;
    assert!(listed.contains("api-alone") && listed.contains("areas"), "{listed}");
    stop(served).await;
}

#[tokio::test]
async fn test_rules_kept_in_the_repository_are_shown_without_a_form() {
    let repo = repo_with_feature_branch();
    let dir = repo.path().join(".cel/rules");
    fs::create_dir_all(&dir).expect("dir");
    let rule = json!({"format": 1, "name": "areas", "engine": "predicate", "severity": "should", "message": "no area",
        "spec": {"kind": "service-has-area"}});
    fs::write(dir.join("areas.json"), rule.to_string()).expect("write");
    commit_all(repo.path(), "a rule");
    let served = serve_repo(repo.path(), &[]).await;
    for path in ["/rules", "/rules/areas", "/new-rule"] {
        let page = reqwest::get(served.url(path)).await.expect("get").text().await.expect("text");
        assert!(page.contains("kept with the project's code"), "{path}: {page}");
        assert!(!page.contains("rule-editor") && !page.contains("Add a rule"), "{path}: {page}");
    }
    stop(served).await;
}
