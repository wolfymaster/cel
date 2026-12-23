mod common;

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use cel_core::{AreaDef, CodeRef, Conventions, ExtractSettings, Manifest, Model, Node, Op, Project, Vocabulary};
use common::*;
use serde_json::{Value, json};

/// How often a wait re-checks the page. The server polls the repository once a second, so
/// checking much faster only burns requests.
const RECHECK: Duration = Duration::from_millis(100);

/// The server's own repository poll interval, in seconds.
const POLL_SECS: &str = "1";

const CORE_COLOUR: &str = "#112233";

fn manifest() -> Manifest {
    let project = Project { name: "demo".to_owned(), description: String::new(), default_branch: None };
    let vocabulary = Vocabulary {
        areas: vec![AreaDef { name: "core".to_owned(), color: CORE_COLOUR.to_owned(), description: String::new() }],
        ..Vocabulary::default()
    };
    Manifest::new(project, vocabulary, Conventions::default(), ExtractSettings::default()).expect("manifest")
}

fn commit_model(work_tree: &Path, model: &Model, message: &str) {
    write_cel(work_tree, model, Some(&manifest()));
    git(work_tree, &["add", "-A"]);
    git(work_tree, &["commit", "--quiet", "-m", message]);
}

/// A second work tree of the repository, where every commit of the test is built. The server
/// polls the main work tree, which therefore never changes while the test runs.
struct Scratch {
    dir: tempfile::TempDir,
}

impl Scratch {
    fn new(repo: &Path) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        git(repo, &["worktree", "add", "--quiet", "--detach", dir.path().to_str().expect("utf8"), "main"]);
        Self { dir }
    }

    /// Commits `model` on `branch`, creating it at main first when `create`. The scratch tree
    /// ends detached, so the branch is free to be deleted.
    fn commit_on_branch(&self, branch: &str, create: bool, model: &Model, message: &str) {
        let path = self.dir.path();
        if create {
            git(path, &["checkout", "--quiet", "-b", branch, "main"]);
        } else {
            git(path, &["checkout", "--quiet", branch]);
        }
        commit_model(path, model, message);
        git(path, &["checkout", "--quiet", "--detach"]);
    }

    /// Merges `branch` into main with a merge commit, moving the `main` ref without touching
    /// the polled work tree.
    fn merge_into_main(&self, branch: &str) {
        let path = self.dir.path();
        git(path, &["checkout", "--quiet", "--detach", "main"]);
        git(path, &["merge", "--quiet", "--no-ff", "-m", "merge", branch]);
        git(path, &["update-ref", "refs/heads/main", "HEAD"]);
    }
}

fn with_node(model: &Model, added: Node) -> Model {
    let mut next = model.clone();
    next.nodes.insert(added.id.clone(), added);
    next
}

/// Whether the page's layer toggles list `layer`.
fn lists_layer(page: &str, layer: &str) -> bool {
    page.contains(&format!("includes(&quot;{layer}&quot;)"))
}

/// Polls the page until the layer list has (`listed`) or lacks `layer`; fails after `WAIT`,
/// showing the last page. A wait for absence is only meaningful once the same name was seen
/// listed, which proves `lists_layer` matches the page's markup.
async fn wait_for_layer(served: &Served, layer: &str, listed: bool) {
    let mut last_page = String::new();
    let waited = tokio::time::timeout(WAIT, async {
        loop {
            last_page = reqwest::get(served.url("/")).await.expect("page").text().await.expect("page text");
            if lists_layer(&last_page, layer) == listed {
                return;
            }
            tokio::time::sleep(RECHECK).await;
        }
    })
    .await;
    assert!(
        waited.is_ok(),
        "layer {layer} was not {} within {WAIT:?}; last page: {last_page}",
        if listed { "listed" } else { "retired" }
    );
}

#[tokio::test]
async fn test_repo_mode_branch_layer_appears_updates_and_retires() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    git(repo, &["init", "--quiet", "-b", "main"]);
    let base = base_model();
    commit_model(repo, &base, "base");
    let scratch = Scratch::new(repo);

    let served = start(config_from(&["--repo", repo.to_str().expect("utf8"), "--poll-interval", POLL_SECS])).await;
    let mut base_view = SseReader::open(&served, json!({"layers": [], "focus": ""})).await;
    let nodes = base_view.until(r#"<g id="nodes">"#).await;
    assert!(class_of(&nodes, "n-db").contains(&"status-unchanged"), "{nodes}");

    // (a) A new branch becomes a layer that shows its node as added.
    let cache = node("cache", "service", None, &["area:core"]);
    scratch.commit_on_branch("feat/cache", true, &with_node(&base, cache.clone()), "add cache");
    wait_for_layer(&served, "feat/cache", true).await;
    let mut layer_view = SseReader::open(&served, json!({"layers": ["feat/cache"], "focus": ""})).await;
    let nodes = layer_view.until(r#"<g id="nodes">"#).await;
    assert!(class_of(&nodes, "n-cache").contains(&"status-added"), "{nodes}");

    // (b) A commit on the branch reaches the open stream, in the node's own element.
    let merged = with_node(&base, Node { name: "cache v2".to_owned(), ..cache });
    scratch.commit_on_branch("feat/cache", false, &merged, "rename cache");
    layer_view.until_element_has("n-cache", "cache v2").await;

    // (c) Merging into main retires the layer, ends the view that showed it and moves the node
    // into the base view.
    scratch.merge_into_main("feat/cache");
    wait_for_layer(&served, "feat/cache", false).await;
    layer_view.until("datastar-patch-signals").await;
    base_view.until_element_has("n-cache", "cache v2").await;
    let mut merged_view = SseReader::open(&served, json!({"layers": [], "focus": ""})).await;
    let nodes = merged_view.until(r#"<g id="nodes">"#).await;
    assert!(class_of(&nodes, "n-cache").contains(&"status-unchanged"), "{nodes}");

    // (d) A branch layer retires when its branch is deleted, and until then agents cannot edit it.
    let queue = node("queue", "service", None, &["area:core"]);
    scratch.commit_on_branch("feat/queue", true, &with_node(&merged, queue), "add queue");
    wait_for_layer(&served, "feat/queue", true).await;
    let agent = Agent::connect(&served).await;
    agent.ok("select_layer", json!({"name": "feat/queue"})).await;
    assert_eq!(agent.error_code_with("apply_ops", json!({"ops": []})).await, "layer_not_editable");
    agent.close().await;
    git(repo, &["branch", "-D", "feat/queue"]);
    wait_for_layer(&served, "feat/queue", false).await;

    served.stop(vec![base_view, layer_view, merged_view]).await;
}

fn set_of(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

fn add_node_ops(added: Node) -> Value {
    json!({ "ops": [serde_json::to_value(Op::AddNode { node: added }).expect("op json")] })
}

/// Takes one lifecycle step and checks the state and the lifecycle tools offered after it.
async fn step(agent: &Agent, tool: &'static str, state: &str, offered: &[&str]) {
    agent.ok(tool, json!({})).await;
    assert_eq!(agent.layer_state("idea").await, state, "after {tool}");
    assert_eq!(agent.lifecycle_tools().await, set_of(offered), "after {tool}");
}

#[tokio::test]
async fn test_repo_mode_drafted_layer_walks_the_lifecycle_and_survives_a_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    git(repo, &["init", "--quiet", "-b", "main"]);
    let base = base_model();
    commit_model(repo, &base, "base");
    let scratch = Scratch::new(repo);
    let repo_arg = repo.to_str().expect("utf8");
    let args = ["--repo", repo_arg, "--poll-interval", POLL_SECS, "--layer-store", "store"];

    // A layer drafted over MCP has no branch, yet lists its tools and takes edits and steps.
    let served = start(config_from(&args)).await;
    let agent = Agent::connect(&served).await;
    agent.ok("create_layer", json!({"name": "idea"})).await;
    assert!(agent.tool_names().await.contains("apply_ops"));
    assert_eq!(agent.lifecycle_tools().await, set_of(&["propose", "abandon"]));
    agent.ok("apply_ops", add_node_ops(node("cache", "service", None, &["area:core"]))).await;
    assert!(agent.ok("diff", json!({})).await.contains("node:cache"));

    step(&agent, "propose", "proposed", &["reject", "abandon"]).await;
    assert_eq!(agent.error_code("approve").await, "guard_failed");
    agent.ok("generate_spec", json!({})).await;
    assert_eq!(agent.lifecycle_tools().await, set_of(&["reject", "approve", "abandon"]));
    step(&agent, "approve", "approved", &["start", "abandon"]).await;
    step(&agent, "start", "implementing", &["request_review", "abandon"]).await;
    agent.ok("apply_ops", add_node_ops(node("queue", "service", None, &[]))).await;
    step(&agent, "request_review", "in_review", &["changes_requested", "abandon"]).await;
    // Without a branch there is no head to be an ancestor of main, so a draft never merges.
    assert_eq!(agent.error_code("merge").await, "guard_failed");
    agent.close().await;
    served.stop(Vec::new()).await;

    // The draft, its state and its changes come back after a restart.
    let served = start(config_from(&args)).await;
    let agent = Agent::connect(&served).await;
    agent.ok("select_layer", json!({"name": "idea"})).await;
    assert_eq!(agent.layer_state("idea").await, "in_review");
    assert_eq!(agent.lifecycle_tools().await, set_of(&["changes_requested", "abandon"]));
    step(&agent, "changes_requested", "implementing", &["request_review", "abandon"]).await;

    // A branch created later under the draft's name is not a layer: the draft keeps the name and
    // stays editable. `feat/later` is created after it, so once it is listed the watcher has seen
    // `idea` too.
    let branch_node = node("branch-only", "service", None, &[]);
    scratch.commit_on_branch("idea", true, &with_node(&base, branch_node), "branch named like the draft");
    scratch.commit_on_branch("feat/later", true, &with_node(&base, node("later", "service", None, &[])), "later");
    wait_for_layer(&served, "feat/later", true).await;
    let diff = agent.ok("diff", json!({})).await;
    assert!(diff.contains("node:cache") && !diff.contains("node:branch-only"), "{diff}");
    agent.ok("apply_ops", add_node_ops(node("worker", "service", None, &[]))).await;
    assert_eq!(agent.layer_state("idea").await, "implementing");

    agent.close().await;
    served.stop(Vec::new()).await;
}

fn code_ref(path: &str) -> CodeRef {
    CodeRef { codebase: None, path: path.to_owned(), symbol: String::new() }
}

#[tokio::test]
async fn test_repo_mode_impact_tool_maps_a_code_change_to_the_diagram() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    git(repo, &["init", "--quiet", "-b", "main"]);
    std::fs::create_dir_all(repo.join("src")).expect("src");
    std::fs::write(repo.join("src/api.ts"), "export function route(): void {}\n").expect("api");
    std::fs::write(repo.join("src/db.ts"), "export const TABLE = 1;\n").expect("db");
    let mut model = base_model();
    for (node, path) in [("api", "src/api.ts"), ("db", "src/db.ts")] {
        model.nodes.get_mut(&id(node)).expect("node").code_refs.push(code_ref(path));
    }
    commit_model(repo, &model, "base");

    // The feature branch edits one function of one file the diagram names.
    let scratch = Scratch::new(repo);
    let tree = scratch.dir.path();
    git(tree, &["checkout", "--quiet", "-b", "feat", "main"]);
    std::fs::write(tree.join("src/api.ts"), "export function route(): void { /* v2 */ }\n").expect("edit");
    git(tree, &["add", "-A"]);
    git(tree, &["commit", "--quiet", "-m", "edit the route"]);
    git(tree, &["checkout", "--quiet", "--detach"]);

    let repo_arg = repo.to_str().expect("utf8");
    let served =
        start(config_from(&["--repo", repo_arg, "--poll-interval", POLL_SECS, "--layer-store", "store"])).await;
    let agent = Agent::connect(&served).await;
    assert!(agent.tool_names().await.contains("impact"));

    let report = agent.ok_json("impact", json!({"base": "main", "head": "feat"})).await;
    assert_eq!((report["base"].as_str(), report["head"].as_str()), (Some("main"), Some("feat")), "{report}");
    let nodes = report["nodes"].as_array().expect("nodes");
    assert_eq!(nodes.len(), 1, "only api owns a changed file: {report}");
    assert_eq!((nodes[0]["node"].as_str(), nodes[0]["name"].as_str()), (Some("node:api"), Some("api name")));
    let file = &nodes[0]["files"][0];
    assert_eq!((file["path"].as_str(), file["status"].as_str()), (Some("src/api.ts"), Some("modified")), "{report}");
    let symbol = &file["symbols"][0];
    assert_eq!((symbol["name"].as_str(), symbol["change"].as_str()), (Some("route"), Some("changed")), "{report}");
    assert_eq!(symbol["edited"], json!([{"start": 1, "end": 1}]), "{report}");
    assert_eq!(report["unmapped"], json!([]), "{report}");
    assert!(report["next_step"].as_str().is_some_and(|s| s.contains("describe_code_change")), "{report}");
    let (base_commit, head_commit) = (report["base_commit"].clone(), report["head_commit"].clone());
    assert_eq!(base_commit.as_str().map(str::len), Some(40), "{report}");

    // The agent's description is kept under the commits, whichever names reach them.
    let described = agent
        .ok_json(
            "describe_code_change",
            json!({"base": base_commit, "head": head_commit, "summaries": [{"node": "node:api", "summary": "Routes v2."}]}),
        )
        .await;
    assert_eq!((described["described"].as_u64(), &described["head_commit"]), (Some(1), &head_commit), "{described}");
    let blank = json!({"base": "main", "head": "feat", "summaries": [{"node": "api", "summary": "  "}]});
    assert_eq!(agent.error_code_with("describe_code_change", blank).await, "invalid_value");

    // Comparing a revision with itself finds nothing; a name that is no revision is refused.
    let same = agent.ok_json("impact", json!({"base": "main", "head": "main"})).await;
    assert_eq!(same["nodes"], json!([]), "{same}");
    assert_eq!(agent.error_code_with("impact", json!({"base": "main", "head": "no-such"})).await, "unknown_revision");
    assert_eq!(agent.error_code_with("impact", json!({"head": "-x"})).await, "invalid_revision");

    agent.close().await;
    served.stop(Vec::new()).await;
}

/// POSTs `signals` to `/impact` the way the page's form does: every signal as a JSON body.
async fn post_impact(served: &Served, signals: Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(served.url("/impact"))
        .header("content-type", "application/json")
        .body(signals.to_string())
        .send()
        .await
        .expect("post")
}

/// A named test on a stream frame.
type Condition<'a> = (&'a str, &'a dyn Fn(&str) -> bool);

/// Reads frames until every condition held for some frame, in whatever order they arrive: one
/// update sends its HTML patches before its SVG ones. Returns the frames read.
async fn until_each(view: &mut SseReader, conditions: &[Condition<'_>]) -> Vec<String> {
    let mut met = vec![false; conditions.len()];
    let mut seen = Vec::new();
    let read = tokio::time::timeout(WAIT, async {
        while met.iter().any(|met| !met) {
            let frame = view.next_frame().await;
            for (done, (_, accept)) in met.iter_mut().zip(conditions) {
                *done = *done || accept(&frame);
            }
            seen.push(frame);
        }
    })
    .await;
    let unmet: Vec<&str> = conditions.iter().zip(&met).filter(|(_, met)| !**met).map(|((name, _), _)| *name).collect();
    assert!(read.is_ok(), "within {WAIT:?} no frame showed: {unmet:?}; saw {seen:#?}");
    seen
}

async fn impact_state(served: &Served) -> Value {
    reqwest::get(served.url("/impact")).await.expect("get").json().await.expect("json")
}

#[tokio::test]
async fn test_repo_mode_code_change_overlay_marks_the_diagram_and_fills_the_sidebar() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    git(repo, &["init", "--quiet", "-b", "main"]);
    std::fs::create_dir_all(repo.join("src")).expect("src");
    std::fs::write(repo.join("src/api.ts"), "export function route(): void {}\n").expect("api");
    std::fs::write(repo.join("src/db.ts"), "export const TABLE = 1;\n").expect("db");
    // `api` lives inside `platform`, which no file names: a change to api must still show on it.
    let mut model = Model::new();
    for n in [
        node("platform", "service", None, &[]),
        node("api", "service", Some("platform"), &[]),
        node("db", "store", None, &[]),
    ] {
        model.nodes.insert(n.id.clone(), n);
    }
    for (node, path) in [("api", "src/api.ts"), ("db", "src/db.ts")] {
        model.nodes.get_mut(&id(node)).expect("node").code_refs.push(code_ref(path));
    }
    commit_model(repo, &model, "base");
    let scratch = Scratch::new(repo);
    let tree = scratch.dir.path();
    git(tree, &["checkout", "--quiet", "-b", "feat", "main"]);
    std::fs::write(tree.join("src/api.ts"), "export function route(): void { /* v2 */ }\n").expect("edit");
    // A file only a layer's node names: unmapped in the base, owned once that layer is shown.
    std::fs::create_dir_all(tree.join("lib")).expect("lib");
    std::fs::write(tree.join("lib/cache.ts"), "export const HIT = 1;\n").expect("cache");
    git(tree, &["add", "-A"]);
    git(tree, &["commit", "--quiet", "-m", "edit the route"]);
    git(tree, &["checkout", "--quiet", "--detach"]);

    let repo_arg = repo.to_str().expect("utf8");
    let served =
        start(config_from(&["--repo", repo_arg, "--poll-interval", POLL_SECS, "--layer-store", "store"])).await;
    let agent = Agent::connect(&served).await;
    agent.ok("create_layer", json!({"name": "caching"})).await;
    let cache = Node { code_refs: vec![code_ref("lib/cache.ts")], ..node("cache", "service", None, &[]) };
    agent.ok("apply_ops", json!({"ops": [serde_json::to_value(Op::AddNode { node: cache }).expect("op")]})).await;
    let page = reqwest::get(served.url("/")).await.expect("page").text().await.expect("text");
    assert!(page.contains(r#"id="impact-form""#) && page.contains(r#"data-bind="impactBase""#), "{page}");
    assert_eq!(impact_state(&served).await["state"], "idle");

    let mut view = SseReader::open(&served, json!({"layers": [], "focus": ""})).await;
    view.until(r#"<g id="nodes">"#).await;

    // Asking marks the nodes the change touches and the container holding one, and lists the files.
    let asked = post_impact(&served, json!({"layers": [], "impactBase": "main", "impactHead": "feat"})).await;
    assert_eq!(asked.status(), 200);
    assert!(asked.headers()["content-type"].to_str().expect("utf8").starts_with("text/event-stream"), "{asked:?}");
    let seen = until_each(
        &mut view,
        &[
            ("platform marked as holding a change", &|frame| {
                frame.contains(r#"id="n-platform""#) && frame.contains("impacted-below")
            }),
            ("the file list", &|frame| element_has(frame, "impact-results", "src/api.ts")),
        ],
    )
    .await;
    let marked = seen.iter().find(|frame| frame.contains(r#"id="n-platform""#)).expect("marked frame");
    assert!(!class_of(marked, "n-platform").contains(&"impacted"), "{marked}");
    let results = seen.iter().find(|frame| element_has(frame, "impact-results", "src/api.ts")).expect("results frame");
    for needle in
        ["main..feat: 2 files changed, 1 nodes touched in the shown layers, 1 unmapped", "api name", "cache.ts"]
    {
        assert!(results.contains(needle), "missing {needle:?} in {results}");
    }
    assert!(!results.contains("cache name"), "a layer that is not shown touches nothing: {results}");

    // An unselected touched node carries a tag that selects it when clicked.
    let mut drilled = SseReader::open(&served, json!({"layers": [], "focus": "platform"})).await;
    let tag = drilled.until(r#"id="cn-api""#).await;
    assert!(tag.contains(r#"class="code-note code-tag" data-select="node:api""#), "{tag}");

    // Selecting the touched node opens its note on the diagram: its files, not yet described.
    let mut selected =
        SseReader::open(&served, json!({"layers": [], "focus": "platform", "selected": "node:api"})).await;
    let note = selected.until(r#"id="cn-api""#).await;
    for needle in ["code-callout", "M src/api.ts", "Not described yet"] {
        assert!(note.contains(needle), "missing {needle:?} in {note}");
    }
    assert!(!note.contains("~ route"), "the changed lines are left to the diff: {note}");

    // An agent's description of the change reaches the open note.
    let summary = json!([{"node": "node:api", "summary": "The route now answers with the v2 payload."}]);
    agent.ok("describe_code_change", json!({"base": "main", "head": "feat", "summaries": summary})).await;
    let described = selected
        .until_where("the described note", |frame| {
            frame.contains(r#"id="cn-api""#) && frame.contains("The route now answers with the v2 payload.")
        })
        .await;
    assert!(described.contains(r#"class="summary""#) && !described.contains("Not described yet"), "{described}");
    assert_eq!(impact_state(&served).await["summaries"]["node:api"], "The route now answers with the v2 payload.");

    // A view with the layer on maps the same change onto the layer's node too.
    let mut layered = SseReader::open(&served, json!({"layers": ["caching"], "focus": ""})).await;
    until_each(
        &mut layered,
        &[
            ("the layer's node marked", &|frame| frame.contains(r#"id="n-cache""#) && frame.contains("impacted")),
            ("the layer's node in the tree", &|frame| {
                element_has(frame, "impact-results", "cache name")
                    && element_has(frame, "impact-results", "2 nodes touched in the shown layers, 0 unmapped")
            }),
        ],
    )
    .await;
    let state = impact_state(&served).await;
    assert_eq!(
        (state["state"].as_str(), state["report"]["nodes"][0]["node"].as_str()),
        (Some("ready"), Some("node:api"))
    );

    // A revision that is no revision is shown in the panel, and the marks go.
    let refused = post_impact(&served, json!({"layers": [], "impactBase": "main", "impactHead": "no-such"})).await;
    assert_eq!(refused.status(), 200, "the page asked; its panel says why");
    until_each(
        &mut view,
        &[
            ("the refusal", &|frame| element_has(frame, "impact-results", "does not name a commit")),
            ("platform unmarked", &|frame| frame.contains(r#"id="n-platform""#) && !frame.contains("impacted-below")),
        ],
    )
    .await;
    assert_eq!(impact_state(&served).await["state"], "failed");

    // A request that is not even shaped like the page's signals is an HTTP error in the one envelope.
    let malformed = reqwest::Client::new()
        .post(served.url("/impact"))
        .header("content-type", "application/json")
        .body("[1,2]")
        .send()
        .await
        .expect("post");
    assert_eq!(malformed.status(), 400);
    let body: Value = malformed.json().await.expect("envelope");
    assert_eq!(body["error"]["code"], "invalid_signals", "{body}");

    let cleared = reqwest::Client::new().delete(served.url("/impact")).send().await.expect("delete");
    assert_eq!(cleared.status(), 200);
    assert_eq!(impact_state(&served).await["state"], "idle");

    agent.close().await;
    served.stop(vec![view, selected, layered]).await;
}

#[tokio::test]
async fn test_a_server_without_a_repository_says_so_in_the_panel() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_cel(dir.path(), &base_model(), None);
    let base_arg = dir.path().to_str().expect("utf8");
    let served = start(config_from(&["--base", base_arg])).await;
    let asked = post_impact(&served, json!({"layers": []})).await;
    assert_eq!(asked.status(), 200);
    let state = impact_state(&served).await;
    assert_eq!(state["state"], "failed", "{state}");
    assert!(state["message"].as_str().expect("message").contains("no git repository"), "{state}");
    served.stop(Vec::new()).await;
}
