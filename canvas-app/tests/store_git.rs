//! What is specific to the git-held stores (hidden-refs and sidecar): where the commits and refs
//! land, what a commit looks like, which names clash, how a sidecar's clone is protected, and which
//! branches are layers. The shared contract is in `store_conformance.rs`.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use canvas_app::{
    AppConfig, CANVAS_MODELS_PREFIX, ContentId, Describes, Error, Expected, GitRefSource, GitRepo, Lineage, ModelAt,
    ModelSource, ModelStore, ProjectIdentity, Serial, Services, StateMeta, StoreConfig, StoreRegistry, StoreSpec,
    WriteRequest,
};
use canvas_extract::{GitConfig, run_git, run_git_with_input};
use common::store_support::{branch, commit_file, git_in, model_files, model_files_with_elements, scratch_git};

const NOW_MS: u64 = 1_700_000_000_000;

struct Rig {
    project_dir: tempfile::TempDir,
    project: GitRepo,
    store: Arc<dyn ModelStore>,
    /// The store's own repository when it is not the project.
    clone: Option<PathBuf>,
    _keep: Vec<tempfile::TempDir>,
}

impl Rig {
    fn project_path(&self) -> &Path {
        self.project_dir.path()
    }

    /// Where the model refs live: the clone for a sidecar, else the project.
    fn models_repo(&self) -> &Path {
        self.clone.as_deref().unwrap_or(self.project_path())
    }
}

fn hidden_refs() -> Rig {
    hidden_refs_with(StoreConfig::default())
}

fn hidden_refs_with(config: StoreConfig) -> Rig {
    let (project_dir, project) = scratch_git();
    let spec: StoreSpec = "hidden-refs".parse().expect("spec");
    let store = StoreRegistry::builtin()
        .open(&spec, project.clone(), None, config, Services::system().expect("services"))
        .expect("store");
    Rig { project_dir, project, store, clone: None, _keep: Vec::new() }
}

fn bare_remote() -> tempfile::TempDir {
    let remote = tempfile::tempdir().expect("temp dir");
    run_git(remote.path(), &["init", "-q", "--bare", "-b", "main"], &GitConfig::default()).expect("bare");
    remote
}

fn sidecar() -> Rig {
    sidecar_with(StoreConfig::default())
}

fn sidecar_with(config: StoreConfig) -> Rig {
    let (project_dir, project) = scratch_git();
    let remote = bare_remote();
    let clones = tempfile::tempdir().expect("temp dir");
    let clone = clones.path().join("clone");
    let spec: StoreSpec = format!("sidecar:{}", remote.path().display()).parse().expect("spec");
    let store = StoreRegistry::builtin()
        .open(&spec, project.clone(), Some(clone.clone()), config, Services::system().expect("services"))
        .expect("store");
    Rig { project_dir, project, store, clone: Some(clone), _keep: vec![remote, clones] }
}

type MakeRig = fn() -> Rig;

fn rigs() -> [(&'static str, MakeRig); 2] {
    [("hidden-refs", hidden_refs), ("sidecar", sidecar)]
}

type MakeRigWith = fn(StoreConfig) -> Rig;

/// Where a model ref of the store lives in `models_repo()`.
fn model_ref(name: &str, branch: &str) -> String {
    match name {
        "hidden-refs" => format!("{CANVAS_MODELS_PREFIX}{branch}"),
        _ => format!("refs/heads/{branch}"),
    }
}

fn plumbing(repo: &Path, args: &[&str], input: &str) -> String {
    let out = run_git_with_input(repo, args, input.as_bytes(), &GitConfig::default()).expect("git");
    String::from_utf8(out).expect("utf8").trim().to_owned()
}

/// Commits a tree an attacker could push: `.canvas/` holding `canvas_entries` (mktree lines), and
/// `root_extra` next to it, and points `refname` at it.
fn forge(repo: &Path, refname: &str, canvas_entries: &str, root_extra: &str) {
    let canvas = plumbing(repo, &["mktree", "--missing"], canvas_entries);
    let root = plumbing(repo, &["mktree"], &format!("040000 tree {canvas}\t.canvas\n{root_extra}"));
    let commit = git_in(repo, &["commit-tree", &root, "-m", "forged"]);
    git_in(repo, &["update-ref", refname, &commit]);
}

fn put(
    rig: &Rig,
    on: &str,
    guide: &str,
    expected: &Expected,
    meta: Option<&StateMeta>,
) -> Result<canvas_app::Revision, Error> {
    let files = model_files_with_elements(guide);
    rig.store.write(&WriteRequest {
        branch: &branch(on),
        files: &files,
        meta,
        expected,
        merged_from: None,
        when_ms: NOW_MS,
    })
}

fn state(serial: u64, described: &str) -> StateMeta {
    StateMeta {
        lineage: "0123456789abcdef0123456789abcdef".parse::<Lineage>().expect("lineage"),
        serial: Serial::new(serial).expect("serial"),
        describes: Some(
            Describes::new("example.com/o/r".parse::<ProjectIdentity>().expect("identity"), described)
                .expect("describes"),
        ),
    }
}

#[test]
fn test_hidden_refs_models_leave_the_worktree_and_branch_listings_alone() {
    let rig = hidden_refs();
    commit_file(rig.project_path(), "code.txt");
    put(&rig, "main", "one", &Expected::Absent, None).expect("write main");
    put(&rig, "feature/x", "two", &Expected::Absent, None).expect("write feature");

    assert_eq!(git_in(rig.project_path(), &["status", "--porcelain"]), "");
    assert!(!rig.project_path().join(".canvas").exists());
    let refs = git_in(rig.project_path(), &["for-each-ref", "--format=%(refname)", "refs/canvas"]);
    assert_eq!(refs, format!("{CANVAS_MODELS_PREFIX}feature/x\n{CANVAS_MODELS_PREFIX}main"));

    // Fetched copies and state refs are written the way a later remote sync would write them.
    let tip = git_in(rig.project_path(), &["rev-parse", &format!("{CANVAS_MODELS_PREFIX}main")]);
    for name in ["refs/canvas/remotes/origin/models/main", "refs/canvas/state/main"] {
        git_in(rig.project_path(), &["update-ref", name, &tip]);
    }
    let listing = rig.project.branches(true).expect("branches");
    let names: Vec<_> = listing.branches.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(names, ["main"], "only the project's own branch: {names:?}");
    assert!(rig.project.canvas_refs().expect("canvas refs").is_empty(), "models are not layer records");
    let stored: Vec<String> = rig.store.branches().expect("branches").iter().map(ToString::to_string).collect();
    assert_eq!(stored, ["feature/x", "main"], "fetched copies are not local models");
}

#[test]
fn test_git_store_reads_through_git_ref_source_and_plain_git() {
    let rig = hidden_refs();
    commit_file(rig.project_path(), "code.txt");
    put(&rig, "main", "one", &Expected::Absent, None).expect("write");

    let source = GitRefSource::new(rig.project_path(), format!("{CANVAS_MODELS_PREFIX}main"), &AppConfig::default())
        .expect("source");
    let canvas = source.load_canvas().expect("load");
    assert_eq!(canvas.guide.as_deref(), Some("one"));
    assert_eq!(canvas.model.nodes.len(), 4);
    let tree = git_in(rig.project_path(), &["ls-tree", "-r", "--name-only", &format!("{CANVAS_MODELS_PREFIX}main")]);
    assert!(tree.lines().all(|path| path.starts_with(".canvas/")), "{tree}");
    assert!(tree.contains(".canvas/nodes/api.json"), "{tree}");
}

#[test]
fn test_git_store_commits_carry_trailers_and_never_pin_the_project_history() {
    for (name, make) in rigs() {
        let rig = make();
        let code = commit_file(rig.project_path(), "code.txt");
        let first = put(&rig, "main", "one", &Expected::Absent, Some(&state(1, &code))).expect(name);
        let second = put(&rig, "main", "two", &Expected::At(first.clone()), Some(&state(2, &code))).expect(name);

        let repo = rig.models_repo();
        let refname = if name == "sidecar" { "refs/heads/main" } else { "refs/canvas/models/main" };
        let message = git_in(repo, &["log", "-1", "--format=%B", refname]);
        let want = format!(
            "canvas model main: serial 2\n\nCanvas-Lineage: 0123456789abcdef0123456789abcdef\nCanvas-Serial: 2\n\
             Canvas-Describes: {code}\nCanvas-Project: example.com/o/r"
        );
        assert_eq!(message, want, "{name}");
        let parents = git_in(repo, &["rev-list", "--parents", "-1", refname]);
        assert_eq!(parents, format!("{} {}", second.as_str(), first.as_str()), "{name}: one model parent only");
        if name == "hidden-refs" {
            let ancestry = git_in(repo, &["rev-list", refname]);
            assert!(!ancestry.contains(&code), "{name}: the described commit is not in the model's history");
        }
        let read = rig.store.read(&ModelAt::Working { branch: &branch("main") }).expect(name).expect("stored");
        assert_eq!(read.meta, Some(state(2, &code)), "{name}");
    }
}

#[test]
fn test_git_store_commits_are_deterministic() {
    let make = || {
        let rig = hidden_refs();
        let first = put(&rig, "main", "one", &Expected::Absent, Some(&state(1, &"a".repeat(40)))).expect("write");
        let second = put(&rig, "main", "two", &Expected::At(first), Some(&state(2, &"a".repeat(40)))).expect("write");
        (second, rig)
    };
    assert_eq!(make().0, make().0, "same files, metadata and time make the same commit in any repository");
}

#[test]
fn test_git_store_rewrite_reuses_the_blobs_of_unchanged_files() {
    let rig = hidden_refs();
    let first = put(&rig, "main", "one", &Expected::Absent, None).expect("write");
    put(&rig, "main", "two", &Expected::At(first.clone()), None).expect("write");
    let blob = |rev: &str, path: &str| git_in(rig.project_path(), &["rev-parse", &format!("{rev}:{path}")]);
    let tip = format!("{CANVAS_MODELS_PREFIX}main");
    assert_eq!(blob(first.as_str(), ".canvas/nodes/api.json"), blob(&tip, ".canvas/nodes/api.json"));
    assert_ne!(blob(first.as_str(), ".canvas/guide.md"), blob(&tip, ".canvas/guide.md"));
}

#[test]
fn test_git_store_refuses_a_clashing_branch_name_clearly() {
    for (name, make) in rigs() {
        for (first, second) in [("a", "a/b"), ("a/b", "a")] {
            let rig = make();
            put(&rig, first, "one", &Expected::Absent, None).expect(name);
            let result = put(&rig, second, "two", &Expected::Absent, None);
            match &result {
                Err(Error::BranchNameClash { branch, existing }) => {
                    assert_eq!((branch.as_str(), existing.as_str()), (second, first))
                }
                other => panic!("{name} {first} then {second}: {other:?}"),
            }
            let message = result.expect_err("clash").to_string();
            assert!(message.contains(first) && message.contains(second), "{message}");
            let listed: Vec<String> = rig.store.branches().expect("branches").iter().map(ToString::to_string).collect();
            assert_eq!(listed, [first], "{name}: nothing was written for the clashing branch");
            put(&rig, "other", "three", &Expected::Absent, None).expect("an unrelated branch still works");
        }
    }
}

#[test]
fn test_sidecar_keeps_a_never_checked_out_clone_of_its_remote() {
    let rig = sidecar();
    put(&rig, "main", "one", &Expected::Absent, None).expect("write");
    let clone = rig.clone.as_deref().expect("clone");
    assert_eq!(git_in(clone, &["rev-parse", "--is-bare-repository"]), "false");
    assert_eq!(git_in(clone, &["config", "--get", "remote.origin.url"]), rig._keep[0].path().display().to_string());
    let top: Vec<_> = fs::read_dir(clone).expect("read").map(|e| e.expect("entry").file_name()).collect();
    assert_eq!(top, [std::ffi::OsString::from(".git")], "no files are ever checked out");
    assert_eq!(git_in(rig.project_path(), &["status", "--porcelain"]), "", "the project is untouched");
    assert!(git_in(rig.project_path(), &["for-each-ref"]).is_empty(), "the project's refs are untouched");
    assert_eq!(git_in(clone, &["for-each-ref", "--format=%(refname)"]), "refs/heads/main");
}

#[test]
fn test_sidecar_reopens_its_own_clone_and_refuses_anything_else() {
    let rig = sidecar();
    put(&rig, "main", "one", &Expected::Absent, None).expect("write");
    let clone = rig.clone.clone().expect("clone");
    let remote = rig._keep[0].path().display().to_string();
    let open = |location: &str, dir: &Path| {
        let spec: StoreSpec = format!("sidecar:{location}").parse().expect("spec");
        StoreRegistry::builtin().open(
            &spec,
            rig.project.clone(),
            Some(dir.to_path_buf()),
            StoreConfig::default(),
            Services::system().expect("services"),
        )
    };

    let again = open(&remote, &clone).expect("the same clone opens again");
    assert!(again.read(&ModelAt::Branch(&branch("main"))).expect("read").is_some(), "its models are still there");

    let other_remote = bare_remote();
    let other = open(&other_remote.path().display().to_string(), &clone);
    assert!(matches!(other, Err(Error::StoreLayout { .. })), "a clone of another remote: {:?}", other.err());

    let foreign = tempfile::tempdir().expect("temp dir");
    fs::write(foreign.path().join("notes.txt"), "mine").expect("file");
    assert!(matches!(open(&remote, foreign.path()), Err(Error::StoreLayout { .. })), "a directory with other contents");

    let empty = tempfile::tempdir().expect("temp dir");
    assert!(matches!(open(&remote, empty.path()), Err(Error::StoreLayout { .. })), "even an empty one");

    let inside_project = rig.project_path().join("sidecar-clone");
    fs::create_dir(&inside_project).expect("dir");
    assert!(
        matches!(open(&remote, &inside_project), Err(Error::StoreLayout { .. })),
        "a directory inside another repository"
    );

    let file = rig.project_path().join("a-file");
    fs::write(&file, "x").expect("file");
    assert!(matches!(open(&remote, &file), Err(Error::StoreLayout { .. })), "a file");
}

#[test]
fn test_layer_branches_are_the_unmerged_branches_whose_model_differs_from_the_base() {
    for (name, make) in rigs() {
        let rig = make();
        let dir = rig.project_path();
        commit_file(dir, "base.txt");
        for code_branch in ["feature/x", "feature/merged", "feature/same"] {
            git_in(dir, &["switch", "-q", "-c", code_branch]);
            commit_file(dir, &format!("{}.txt", code_branch.replace('/', "-")));
            git_in(dir, &["switch", "-q", "main"]);
        }
        git_in(dir, &["merge", "-q", "--ff-only", "feature/merged"]);
        commit_file(dir, "later.txt");
        // A model written before its code: the branch sits on the base's own commit.
        git_in(dir, &["branch", "feature/ahead", "main"]);
        // Code that is only on the remote.
        git_in(dir, &["update-ref", "refs/remotes/origin/feature/remote", "feature/x"]);
        for (model_branch, guide) in [
            ("main", "base"),
            ("feature/x", "changed"),
            ("feature/ahead", "ahead"),
            ("feature/remote", "remote"),
            ("feature/merged", "also changed"),
            ("feature/same", "base"),
            ("no-code-branch", "changed"),
        ] {
            put(&rig, model_branch, guide, &Expected::Absent, None).expect(name);
        }
        let discover = |remote| canvas_app::layer_branches(rig.store.as_ref(), &rig.project, &branch("main"), remote);
        let names = |found: Vec<canvas_app::LayerBranch>| -> Vec<String> {
            found.iter().filter(|l| l.layer_content().is_some()).map(|l| l.branch.to_string()).collect()
        };
        let layers = discover(false).expect(name);
        assert_eq!(names(layers.clone()), ["feature/ahead", "feature/x"], "{name}");
        assert_eq!(names(discover(true).expect(name)), ["feature/ahead", "feature/remote", "feature/x"], "{name}");
        let verdicts: Vec<(String, &str)> = layers
            .iter()
            .map(|l| {
                let word = match l.verdict {
                    canvas_app::LayerVerdict::Layer(_) => "layer",
                    canvas_app::LayerVerdict::SameAsBase => "same",
                    canvas_app::LayerVerdict::Merged => "merged",
                    canvas_app::LayerVerdict::NoCode => "no code",
                };
                (l.branch.to_string(), word)
            })
            .collect();
        let expected = [
            ("feature/ahead", "layer"),
            ("feature/merged", "merged"),
            ("feature/remote", "no code"),
            ("feature/same", "same"),
            ("feature/x", "layer"),
            ("no-code-branch", "no code"),
        ];
        assert_eq!(verdicts, expected.map(|(b, v)| (b.to_owned(), v)), "{name}");
        let content = rig.store.content_at(&ModelAt::Branch(&branch("feature/x"))).expect(name);
        let x = layers.iter().find(|l| l.branch.as_str() == "feature/x").expect(name);
        assert_eq!(x.layer_content().cloned(), content, "{name}");
        assert_ne!(Some(ContentId::of_files(&model_files("x"))), content, "{name}: git content ids are tree hashes");
    }
}

#[test]
fn test_layer_branches_need_a_base_model_and_a_base_code_branch() {
    let rig = hidden_refs();
    let none = canvas_app::layer_branches(rig.store.as_ref(), &rig.project, &branch("main"), false);
    assert!(matches!(none, Err(Error::NoStoredModel { .. })), "{none:?}");
    put(&rig, "main", "base", &Expected::Absent, None).expect("write");
    let unborn = canvas_app::layer_branches(rig.store.as_ref(), &rig.project, &branch("main"), false);
    assert!(matches!(unborn, Err(Error::BranchNotFound(_))), "{unborn:?}");
}

#[test]
fn test_freshness_of_a_stored_model_follows_the_project_branch() {
    let rig = hidden_refs();
    let described = commit_file(rig.project_path(), "a.txt");
    let mut meta = state(1, &described);
    let identity = ProjectIdentity::of_project(None, rig.project.toplevel()).expect("identity");
    meta.describes = Some(Describes::new(identity, &described).expect("describes"));
    put(&rig, "main", "one", &Expected::Absent, Some(&meta)).expect("write");
    let stored = rig.store.read(&ModelAt::Working { branch: &branch("main") }).expect("read").expect("stored");
    let describes = stored.meta.expect("meta").describes.expect("describes");
    let head = commit_file(rig.project_path(), "b.txt");
    let found = canvas_app::freshness(&rig.project, &describes, &head, &StoreConfig::default()).expect("freshness");
    assert_eq!(found, canvas_app::Freshness::Behind { commits: 1 });
}

#[test]
fn test_git_store_refuses_hostile_trailers_on_read() {
    let rig = hidden_refs();
    put(&rig, "main", "one", &Expected::Absent, None).expect("write");
    let repo = rig.project_path();
    let tree = git_in(repo, &["rev-parse", &format!("{CANVAS_MODELS_PREFIX}main^{{tree}}")]);
    let forged = git_in(repo, &["commit-tree", &tree, "-m", "x\n\nCanvas-Lineage: nope\nCanvas-Serial: 1"]);
    git_in(repo, &["update-ref", &format!("{CANVAS_MODELS_PREFIX}forged"), &forged]);
    let result = rig.store.read(&ModelAt::Branch(&branch("forged")));
    assert!(matches!(result, Err(Error::InvalidTrailer { .. })), "{result:?}");
}

#[test]
fn test_git_store_refuses_a_commit_without_a_canvas_directory() {
    let rig = hidden_refs();
    let repo = rig.project_path();
    let empty_tree = git_in(repo, &["mktree"]);
    let commit = git_in(repo, &["commit-tree", &empty_tree, "-m", "empty"]);
    git_in(repo, &["update-ref", &format!("{CANVAS_MODELS_PREFIX}empty"), &commit]);
    let result = rig.store.read(&ModelAt::Branch(&branch("empty")));
    assert!(matches!(result, Err(Error::StoreLayout { .. })), "{result:?}");
}

#[test]
fn test_git_store_second_write_of_the_same_model_is_not_a_new_commit() {
    for (name, make) in rigs() {
        let rig = make();
        let first = put(&rig, "main", "one", &Expected::Absent, Some(&state(1, &"a".repeat(40)))).expect(name);
        let again =
            put(&rig, "main", "one", &Expected::At(first.clone()), Some(&state(1, &"a".repeat(40)))).expect(name);
        assert_eq!(again, first, "{name}");
        let count = git_in(rig.models_repo(), &["rev-list", "--all", "--count"]);
        assert_eq!(count, "1", "{name}");
    }
}

#[test]
fn test_git_stores_refuse_hostile_trees_on_read() {
    let rigs: [(&str, MakeRigWith); 2] = [("hidden-refs", hidden_refs_with), ("sidecar", sidecar_with)];
    for (name, make) in rigs {
        let small = StoreConfig {
            model_limits: canvas_app::ModelLimits { max_bytes: 4096, ..canvas_app::ModelLimits::default() },
            ..StoreConfig::default()
        };
        let rig = make(small);
        put(&rig, "main", "one", &Expected::Absent, None).expect(name);
        let repo = rig.models_repo();
        let big = plumbing(repo, &["hash-object", "-w", "--stdin"], &"x".repeat(8192));
        let link = plumbing(repo, &["hash-object", "-w", "--stdin"], "/etc/passwd");
        let stray = plumbing(repo, &["hash-object", "-w", "--stdin"], "stray");
        let gitlink = "a".repeat(40);
        let cases = [
            ("symlink", format!("120000 blob {link}\tevil"), String::new(), "UnsupportedEntry"),
            ("gitlink", format!("160000 commit {gitlink}\tmod"), String::new(), "UnsupportedEntry"),
            ("oversized blob", format!("100644 blob {big}\tbig.txt"), String::new(), "ModelTooLarge"),
            ("sibling", String::new(), format!("100644 blob {stray}\tREADME\n"), "StoreLayout"),
        ];
        for (why, entries, extra, want) in cases {
            forge(repo, &model_ref(name, "evil"), &entries, &extra);
            let result = rig.store.read(&ModelAt::Branch(&branch("evil")));
            let got = match &result {
                Err(Error::UnsupportedEntry(_)) => "UnsupportedEntry",
                Err(Error::ModelTooLarge { .. }) => "ModelTooLarge",
                Err(Error::StoreLayout { .. }) => "StoreLayout",
                other => panic!("{name} {why}: {other:?}"),
            };
            assert_eq!(got, want, "{name} {why}");
        }
    }
}

#[test]
fn test_sidecar_refuses_a_plain_clone_of_its_remote() {
    let rig = sidecar();
    let remote = rig._keep[0].path().display().to_string();
    let elsewhere = tempfile::tempdir().expect("temp dir");
    let theirs = elsewhere.path().join("their-clone");
    git_in(elsewhere.path(), &["clone", "-q", &remote, theirs.to_str().expect("utf8")]);
    let spec: StoreSpec = format!("sidecar:{remote}").parse().expect("spec");
    let result = StoreRegistry::builtin().open(
        &spec,
        rig.project.clone(),
        Some(theirs.clone()),
        StoreConfig::default(),
        Services::system().expect("services"),
    );
    assert!(matches!(result, Err(Error::StoreLayout { .. })), "a user's own clone: {:?}", result.err());
    assert_eq!(git_in(&theirs, &["for-each-ref"]), "", "its refs were not touched");
}

#[test]
fn test_sidecar_creates_nothing_until_the_first_write() {
    let rig = sidecar();
    let clone = rig.clone.clone().expect("clone");
    assert!(rig.store.read(&ModelAt::Branch(&branch("main"))).expect("read").is_none());
    assert!(rig.store.branches().expect("branches").is_empty());
    assert!(!clone.exists(), "reading made the working copy");
    put(&rig, "main", "one", &Expected::Absent, None).expect("write");
    assert!(clone.join(".git").is_dir());
    let mode = fs::metadata(&clone).expect("meta").permissions();
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777, 0o700);
    let siblings: Vec<_> = fs::read_dir(clone.parent().expect("parent")).expect("read").collect();
    assert_eq!(siblings.len(), 1, "no staging directory is left: {siblings:?}");
}

#[test]
fn test_sidecar_first_writers_racing_share_one_working_copy() {
    let rig = sidecar();
    let clone = rig.clone.clone().expect("clone");
    let remote = rig._keep[0].path().display().to_string();
    let spec: StoreSpec = format!("sidecar:{remote}").parse().expect("spec");
    let stores: Vec<Arc<dyn ModelStore>> = (0..4)
        .map(|_| {
            StoreRegistry::builtin()
                .open(
                    &spec,
                    rig.project.clone(),
                    Some(clone.clone()),
                    StoreConfig::default(),
                    Services::system().expect("services"),
                )
                .expect("open")
        })
        .collect();
    let start = std::sync::Barrier::new(stores.len());
    std::thread::scope(|scope| {
        for (index, store) in stores.iter().enumerate() {
            let (start, files) = (&start, model_files("one"));
            scope.spawn(move || {
                start.wait();
                let name = branch(&format!("b{index}"));
                let req = WriteRequest {
                    branch: &name,
                    files: &files,
                    meta: None,
                    expected: &Expected::Absent,
                    merged_from: None,
                    when_ms: NOW_MS,
                };
                store.write(&req).expect("every racer writes its branch");
            });
        }
    });
    let all = stores[0].branches().expect("branches");
    assert_eq!(all.len(), 4, "{all:?}");
    let siblings: Vec<_> = fs::read_dir(clone.parent().expect("parent")).expect("read").collect();
    assert_eq!(siblings.len(), 1, "no staging directory is left: {siblings:?}");
}

#[test]
fn test_sidecar_failed_creation_leaves_nothing_behind() {
    let rig = sidecar();
    let locked = tempfile::tempdir().expect("temp dir");
    let clone = locked.path().join("clone");
    let remote = rig._keep[0].path().display().to_string();
    let spec: StoreSpec = format!("sidecar:{remote}").parse().expect("spec");
    let store = StoreRegistry::builtin()
        .open(
            &spec,
            rig.project.clone(),
            Some(clone.clone()),
            StoreConfig::default(),
            Services::system().expect("services"),
        )
        .expect("open");
    let mut readonly = fs::metadata(locked.path()).expect("meta").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut readonly, 0o500);
    fs::set_permissions(locked.path(), readonly.clone()).expect("lock");
    let result = put_to(&*store, "main");
    std::os::unix::fs::PermissionsExt::set_mode(&mut readonly, 0o700);
    fs::set_permissions(locked.path(), readonly).expect("unlock");
    assert!(matches!(result, Err(Error::Io { .. })), "{result:?}");
    assert_eq!(fs::read_dir(locked.path()).expect("read").count(), 0, "nothing was left");
}

fn put_to(store: &dyn ModelStore, on: &str) -> Result<canvas_app::Revision, Error> {
    let files = model_files("one");
    store.write(&WriteRequest {
        branch: &branch(on),
        files: &files,
        meta: None,
        expected: &Expected::Absent,
        merged_from: None,
        when_ms: NOW_MS,
    })
}
