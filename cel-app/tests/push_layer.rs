//! Pushing a drafted layer to the repository a project's model is kept in.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use cel_app::{AppConfig, Error, LayerStoreKind, LiveApp, PushConfig, RepoConfig, RepoWatcher, SystemClock};
use cel_core::{Id, LifecycleState, NodePatch, Op};

fn git(dir: &Path, args: &[&str]) -> String {
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"];
    let output = Command::new("git").arg("-C").arg(dir).args(identity).args(args).output().expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

struct Rig {
    dir: tempfile::TempDir,
    config: RepoConfig,
    app: LiveApp,
    watcher: RepoWatcher<SystemClock>,
}

impl Rig {
    /// A bare host repository with code and a model, and a server's app over a clone of it that pushes
    /// to `address`, or to the host.
    fn new(address: Option<&str>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let (host, work) = (dir.path().join("host.git"), dir.path().join("work"));
        git(dir.path(), &["init", "-q", "--bare", "-b", "main", "host.git"]);
        git(dir.path(), &["clone", "-q", "host.git", "work"]);
        git(&work, &["checkout", "-q", "-b", "main"]);
        for (path, text) in common::files_of(&common::base_model()) {
            let path = work.join(path);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, text).expect("write");
        }
        fs::create_dir(work.join("src")).expect("mkdir");
        fs::write(work.join("src/main.rs"), "fn main() {}\n").expect("write");
        fs::write(work.join("run é.sh"), "true\n").expect("write");
        #[cfg(unix)]
        std::os::unix::fs::symlink("src/main.rs", work.join("link")).expect("link");
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "one"]);
        git(&work, &["push", "-q", "origin", "main"]);
        let push = PushConfig {
            author: "Ada Lovelace <ada@example.com>".parse().expect("author"),
            address: Some(address.map_or_else(|| host.display().to_string(), str::to_owned)),
        };
        let config = RepoConfig {
            push: Some(push),
            follow_origin: true,
            layer_store: LayerStoreKind::Store,
            ..RepoConfig::default()
        };
        let (app, watcher) = common::live_in_repo(&work, config.clone(), AppConfig::default()).expect("starts");
        Self { dir, config, app, watcher }
    }

    fn restart(&mut self) {
        let started = common::live_in_repo(&self.work(), self.config.clone(), AppConfig::default());
        (self.app, self.watcher) = started.expect("starts");
    }

    /// Merges `branch` on the host as one squashed commit, with the contract of each of `reworded`
    /// changed on the way, deletes the branch and takes over the result.
    fn merge_on_host(&mut self, branch: &str, reworded: &[&str]) {
        let work = self.work();
        git(&work, &["fetch", "-q", "origin"]);
        git(&work, &["merge", "-q", "--squash", &format!("origin/{branch}")]);
        git(&work, &["commit", "-q", "-m", "squashed"]);
        git(&work, &["push", "-q", "origin", "main", &format!(":{branch}")]);
        for id in reworded {
            self.reword(id);
        }
        self.pull();
    }

    /// Changes the contract of a node on the host's default branch.
    fn reword(&self, id: &str) {
        let (work, path) = (self.work(), format!(".cel/nodes/{id}.json"));
        let text = fs::read_to_string(work.join(&path)).expect("node");
        let mut node: serde_json::Value = serde_json::from_str(&text).expect("json");
        node["contract"] = "Reworded in review.".into();
        fs::write(work.join(&path), serde_json::to_string_pretty(&node).expect("json") + "\n").expect("write");
        git(&work, &["commit", "-q", "-am", "reword"]);
        git(&work, &["push", "-q", "origin", "main"]);
    }

    fn host(&self) -> PathBuf {
        self.dir.path().join("host.git")
    }

    fn work(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    fn add(&self, layer: &str, id: &str) {
        self.app.apply_ops(layer, &[Op::AddNode { node: common::node(id, "service", None, &[]) }]).expect("ops");
    }

    fn draft(&self, layer: &str, id: &str) {
        self.app.create_layer(layer).expect("layer");
        self.add(layer, id);
    }

    fn branches(&self) -> BTreeSet<String> {
        let listed = git(&self.host(), &["for-each-ref", "--format=%(refname)"]);
        listed.lines().map(|line| line.trim_start_matches("refs/heads/").to_owned()).collect()
    }

    /// Takes over what the host has, as the watcher's fetch does.
    fn pull(&mut self) {
        git(&self.work(), &["pull", "-q", "--ff-only", "origin", "main"]);
        self.watcher.refresh(&self.app).expect("refresh");
    }
}

#[test]
fn test_a_layer_is_pushed_as_one_commit_on_a_new_branch_and_closed_once_that_is_merged() {
    let mut rig = Rig::new(None);
    let main = git(&rig.host(), &["rev-parse", "main"]);
    rig.draft("feat/queue", "queue");
    let before = rig.app.layer("feat/queue").expect("layer");
    assert!(before.pushable && !before.promotable && before.pushed.is_none());

    let pushed = rig.app.push_layer("feat/queue").expect("pushed");

    assert!(pushed.branch.starts_with("cel/feat/queue-"), "{pushed:?}");
    assert_eq!(rig.branches(), BTreeSet::from(["main".to_owned(), pushed.branch.clone()]), "and no refs of cel's own");
    assert_eq!(git(&rig.host(), &["rev-parse", "main"]), main, "the default branch is left alone");
    let show = |format: &str| git(&rig.host(), &["show", "-s", &format!("--format={format}"), &pushed.branch]);
    assert_eq!(show("%an <%ae> / %cn <%ce>"), "Ada Lovelace <ada@example.com> / Ada Lovelace <ada@example.com>");
    assert_eq!(show("%P"), main);
    assert_eq!(show("%B").trim(), "docs: update the cel diagram\n\nApplies the layer feat/queue.");
    let changed = git(&rig.host(), &["diff", "--name-status", "main", &pushed.branch]);
    assert_eq!(changed, "A\t.cel/nodes/queue.json", "modes, other files and odd names are kept");
    assert_eq!(git(&rig.work(), &["status", "--porcelain"]), "", "the clone's own files are left alone");
    let after = rig.app.layer("feat/queue").expect("layer");
    assert_eq!((after.state, after.pushed), (LifecycleState::Drafting, Some(pushed.clone())));
    assert!(matches!(rig.app.promote("feat/queue"), Err(Error::ModelNotOwned)), "it is not merged yet");

    // Squashed, so the commit itself never arrives.
    git(&rig.work(), &["fetch", "-q", "origin"]);
    git(&rig.work(), &["merge", "-q", "--squash", &format!("origin/{}", pushed.branch)]);
    git(&rig.work(), &["commit", "-q", "-m", "squashed"]);
    git(&rig.work(), &["push", "-q", "origin", "main"]);
    rig.pull();
    let merged = rig.app.layer("feat/queue").expect("layer");
    assert!(merged.promotable && !merged.pushable, "{merged:?}");
    assert!(matches!(rig.app.push_layer("feat/queue"), Err(Error::NothingToPush { .. })));
    assert!(rig.app.promote("feat/queue").expect("closed"));
    let closed = rig.app.layer("feat/queue").expect("layer");
    assert_eq!((closed.state, closed.promotable, closed.pushable), (LifecycleState::Merged, false, false));
    assert!(matches!(rig.app.push_layer("feat/queue"), Err(Error::LayerTerminal { .. })));
}

#[test]
fn test_a_layer_edited_in_its_pull_request_is_closed_and_never_pushed_over_the_edit() {
    let mut rig = Rig::new(None);
    rig.draft("plan", "queue");
    rig.add("plan", "cache");
    let pushed = rig.app.push_layer("plan").expect("pushed");
    rig.merge_on_host(&pushed.branch, &["queue"]);
    // What was pushed is known after a restart too.
    rig.restart();

    let layer = rig.app.layer("plan").expect("layer");
    assert!(layer.superseded && layer.promotable && !layer.pushable, "{layer:?}");
    assert!(matches!(rig.app.push_layer("plan"), Err(Error::LayerSuperseded { .. })));
    assert_eq!(rig.branches(), BTreeSet::from(["main".to_owned()]));
    assert!(rig.app.promote("plan").expect("closed"));
    assert_eq!(rig.app.layer("plan").expect("layer").state, LifecycleState::Merged);
    let queue = rig.app.base().nodes.into_values().find(|node| node.id.as_str() == "queue").expect("queue");
    assert_eq!(queue.contract, "Reworded in review.", "closing changes nothing in the model");
}

#[test]
fn test_a_pushed_layer_goes_on_while_nothing_newer_arrived() {
    let mut rig = Rig::new(None);
    rig.draft("plan", "queue");
    let first = rig.app.push_layer("plan").expect("pushed");
    // The pull request was turned down.
    git(&rig.work(), &["push", "-q", "origin", &format!(":{}", first.branch)]);
    rig.pull();
    let layer = rig.app.layer("plan").expect("layer");
    assert!(layer.pushable && !layer.promotable && !layer.superseded, "{layer:?}");
    assert_eq!(rig.app.push_layer("plan").expect("pushed again").branch, first.branch);

    // Merged as it was, and then worked on.
    rig.merge_on_host(&first.branch, &[]);
    rig.add("plan", "cache");
    let layer = rig.app.layer("plan").expect("layer");
    assert!(layer.pushable && !layer.promotable && !layer.superseded, "{layer:?}");
    let second = rig.app.push_layer("plan").expect("pushed");
    assert_ne!(second.branch, first.branch);

    // The layer does not change that box any more, so pushing it again undoes nothing.
    assert_eq!(rig.app.layer("plan").expect("layer").change_count, 1);
    rig.reword("queue");
    rig.pull();
    rig.app.push_layer("plan").expect("pushed");
}

#[test]
fn test_a_layer_goes_on_when_the_branch_of_an_earlier_push_is_merged() {
    // With `reviewed` the second branch is merged instead, and what only that one had is edited.
    for reviewed in [false, true] {
        let mut rig = Rig::new(None);
        rig.draft("plan", "queue");
        let first = rig.app.push_layer("plan").expect("pushed");
        let patch = NodePatch { contract: Some("Newest wording.".to_owned()), ..NodePatch::default() };
        let id: Id = "queue".parse().expect("id");
        rig.app.apply_ops("plan", &[Op::UpdateNode { id, patch }]).expect("ops");
        rig.add("plan", "cache");
        let second = rig.app.push_layer("plan").expect("pushed");
        assert_ne!(second.branch, first.branch);

        if !reviewed {
            rig.merge_on_host(&first.branch, &[]);
            let layer = rig.app.layer("plan").expect("layer");
            assert!(layer.pushable && !layer.promotable && !layer.superseded, "{layer:?}");
            assert_eq!(layer.pushed.expect("pushed").branch, second.branch, "the second branch is still shown");
            rig.app.push_layer("plan").expect("the newest wording can be pushed");
            continue;
        }
        rig.merge_on_host(&second.branch, &["cache"]);
        let layer = rig.app.layer("plan").expect("layer");
        assert!(layer.superseded && !layer.pushable, "{layer:?}");
    }
}

#[test]
fn test_a_change_to_what_the_repository_had_before_the_push_is_noticed() {
    let mut rig = Rig::new(None);
    rig.draft("plan", "queue");
    rig.add("plan", "cache");
    rig.draft("other", "queue");
    let other = rig.app.push_layer("other").expect("pushed");
    rig.merge_on_host(&other.branch, &[]);
    assert_eq!(rig.app.layer("plan").expect("layer").change_count, 2);
    rig.app.push_layer("plan").expect("pushed");
    assert!(!rig.app.layer("plan").expect("layer").superseded);

    rig.reword("queue");
    rig.pull();
    assert!(rig.app.layer("plan").expect("layer").superseded);
    assert!(matches!(rig.app.push_layer("plan"), Err(Error::LayerSuperseded { .. })));
}

#[test]
fn test_a_branch_that_is_there_is_never_overwritten() {
    let rig = Rig::new(None);
    rig.draft("plan", "queue");
    let first = rig.app.push_layer("plan").expect("pushed");
    // Somebody went on working on the branch.
    let work = rig.work();
    git(&work, &["fetch", "-q", "origin"]);
    git(&work, &["checkout", "-q", "-b", "mine", &format!("origin/{}", first.branch)]);
    git(&work, &["commit", "-q", "--allow-empty", "-m", "more"]);
    git(&work, &["push", "-q", "origin", &format!("mine:{}", first.branch)]);
    let tip = git(&rig.host(), &["rev-parse", &first.branch]);

    assert_eq!(rig.app.push_layer("plan").expect("there already"), first);
    assert_eq!(git(&rig.host(), &["rev-parse", &first.branch]), tip);

    rig.add("plan", "cache");
    let second = rig.app.push_layer("plan").expect("pushed");
    assert_ne!(second.branch, first.branch, "a changed layer gets a branch of its own");
    assert_eq!(git(&rig.host(), &["rev-parse", &first.branch]), tip);
    assert_eq!(rig.branches().len(), 3);
}

#[cfg(unix)]
#[test]
fn test_what_the_host_answers_is_passed_on() {
    use std::os::unix::fs::PermissionsExt;

    let rig = Rig::new(None);
    rig.draft("plan", "queue");
    let hook = |name: &str, text: &str| {
        let path = rig.host().join("hooks").join(name);
        fs::create_dir_all(path.parent().expect("hooks")).expect("mkdir");
        fs::write(&path, format!("#!/bin/sh\n{text}\n")).expect("write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
    };
    hook("pre-receive", "exit 1");
    let refused = rig.app.push_layer("plan");
    assert!(
        matches!(&refused, Err(Error::LayerNotPushed { reason, .. }) if reason.contains("declined")),
        "{refused:?}"
    );
    assert_eq!(rig.branches().len(), 1);
    assert!(rig.app.layer("plan").expect("layer").pushed.is_none());

    hook("pre-receive", "exit 0");
    hook("post-receive", "read old new ref; echo \"Visit https://h.test/new/${ref#refs/heads/} now\" >&2");
    let pushed = rig.app.push_layer("plan").expect("pushed");
    assert_eq!(pushed.link, Some(format!("https://h.test/new/{}", pushed.branch)));
    assert_eq!(rig.app.push_layer("plan").expect("again"), pushed, "the link is remembered");
}

#[test]
fn test_a_layer_is_not_pushed_when_it_cannot_be() {
    let rig = Rig::new(Some("/nowhere/at/all"));
    rig.draft("plan", "queue");
    assert!(matches!(rig.app.push_layer("plan"), Err(Error::LayerNotPushed { .. })));
    assert!(matches!(rig.app.push_layer("nope"), Err(Error::UnknownLayer(_))));
    rig.app.create_layer("empty").expect("layer");
    assert!(matches!(rig.app.push_layer("empty"), Err(Error::NothingToPush { .. })));
    assert!(!rig.app.layer("empty").expect("layer").promotable, "nothing says an empty layer arrived");

    // `origin` is a path here, which is no ssh address, so there is nowhere to push to.
    let author = "Ada <ada@example.com>".parse().expect("author");
    for push in [None, Some(PushConfig { author, address: None })] {
        let config = RepoConfig { push, ..RepoConfig::default() };
        let (app, _watcher) = common::live_in_repo(&rig.work(), config, AppConfig::default()).expect("starts");
        app.create_layer("plan").expect("layer");
        app.apply_ops("plan", &[Op::AddNode { node: common::node("queue", "service", None, &[]) }]).expect("ops");
        assert!(!app.layer("plan").expect("layer").pushable);
        assert!(matches!(app.push_layer("plan"), Err(Error::PushNotSetUp)));
    }
}
