mod common;

use std::path::Path;
use std::time::Duration;

use canvas_core::{AreaDef, Conventions, ExtractSettings, Manifest, Model, Node, Project, Vocabulary};
use common::*;
use serde_json::json;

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
    write_canvas(work_tree, model, Some(&manifest()));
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
