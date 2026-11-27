mod common;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use canvas_app::{
    App, AppConfig, DirSource, Error, GitRefSource, InMemoryLayerStore, ModelSource, NamedSource, NeverMerged,
    SourceSpec, check_unique, live_app,
};
use canvas_core::{Model, Op};
use common::*;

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

fn write_canvas(repo: &Path, model: &Model) {
    let canvas = repo.join(".canvas");
    if canvas.exists() {
        fs::remove_dir_all(&canvas).expect("clear");
    }
    for (path, text) in files_of(model) {
        let target = repo.join(path);
        fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        fs::write(target, text).expect("write");
    }
}

/// A repo whose first commit has no `.canvas/`, whose second holds `base_model`, and whose third
/// adds a node.
fn repo_with_history() -> (tempfile::TempDir, Model, Model) {
    let dir = tempfile::tempdir().expect("tempdir");
    git(dir.path(), &["init", "-q", "-b", "main"]);
    fs::write(dir.path().join("README"), "hi").expect("write");
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", "init"]);

    let first = base_model();
    write_canvas(dir.path(), &first);
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", "canvas"]);

    let mut second = first.clone();
    let extra = node("cache", "service", None, &[]);
    second.nodes.insert(extra.id.clone(), extra);
    write_canvas(dir.path(), &second);
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "-q", "-m", "more canvas"]);
    (dir, first, second)
}

fn git_source(dir: &Path, rev: &str) -> GitRefSource {
    GitRefSource::new(dir, rev, &AppConfig::default()).expect("source")
}

#[test]
fn test_dir_source_reads_working_tree() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_canvas(dir.path(), &base_model());
    assert_eq!(DirSource::new(dir.path()).load().expect("load"), base_model());
}

#[test]
fn test_dir_source_errors() {
    let empty = tempfile::tempdir().expect("tempdir");
    assert!(matches!(DirSource::new(empty.path()).load(), Err(Error::MissingCanvas(_))));

    let broken = tempfile::tempdir().expect("tempdir");
    fs::create_dir_all(broken.path().join(".canvas/nodes")).expect("mkdir");
    fs::write(broken.path().join(".canvas/nodes/x.json"), "{ nope").expect("write");
    assert!(matches!(DirSource::new(broken.path()).load(), Err(Error::Core(canvas_core::Error::BadJson { .. }))));

    let stray = tempfile::tempdir().expect("tempdir");
    fs::create_dir_all(stray.path().join(".canvas")).expect("mkdir");
    fs::write(stray.path().join(".canvas/README"), "x").expect("write");
    assert!(matches!(DirSource::new(stray.path()).load(), Err(Error::Core(canvas_core::Error::UnexpectedPath(_)))));
}

#[test]
fn test_git_ref_source_reads_each_commit() {
    let (dir, first, second) = repo_with_history();
    assert_eq!(git_source(dir.path(), "HEAD").load().expect("head"), second);
    assert_eq!(git_source(dir.path(), "HEAD~1").load().expect("parent"), first);
    assert_eq!(git_source(dir.path(), "main").load().expect("branch"), second);
}

#[test]
fn test_git_ref_source_ignores_uncommitted_changes() {
    let (dir, _, second) = repo_with_history();
    write_canvas(dir.path(), &base_model());
    assert_eq!(git_source(dir.path(), "HEAD").load().expect("load"), second);
}

#[test]
fn test_git_ref_source_missing_canvas_at_early_commit() {
    let (dir, ..) = repo_with_history();
    assert!(matches!(git_source(dir.path(), "HEAD~2").load(), Err(Error::MissingCanvas(_))));
}

#[test]
fn test_git_ref_source_bad_rev_and_bad_repo_are_git_failures() {
    let (dir, ..) = repo_with_history();
    let err = git_source(dir.path(), "no-such-rev").load().expect_err("bad rev");
    assert!(matches!(err, Error::GitFailed { code: Some(code), .. } if code != 0), "{err:?}");
    let plain = tempfile::tempdir().expect("tempdir");
    assert!(matches!(git_source(plain.path(), "HEAD").load(), Err(Error::GitFailed { .. })));
}

#[test]
fn test_git_ref_source_timeout_is_its_own_error() {
    let (dir, ..) = repo_with_history();
    let config = AppConfig { git_timeout: std::time::Duration::from_nanos(1), ..AppConfig::default() };
    let source = GitRefSource::new(dir.path(), "HEAD", &config).expect("source");
    // One nanosecond cannot cover running git, so the first command hits its deadline.
    assert!(matches!(source.load(), Err(Error::GitTimeout { .. })));
}

#[test]
fn test_git_ref_source_rejects_option_like_revs() {
    for rev in ["", "--upload-pack=x", "-p"] {
        assert!(
            matches!(GitRefSource::new(".", rev, &AppConfig::default()), Err(Error::InvalidSource { .. })),
            "{rev:?}"
        );
    }
}

#[test]
fn test_source_spec_parsing_table() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path().display().to_string();
    let at_dir = dir.path().join("we@ird");
    fs::create_dir(&at_dir).expect("mkdir");
    let at = at_dir.display().to_string();

    let ok = |s: SourceSpec| Some(s);
    let git_ref = |repo: &str, rev: &str| SourceSpec::GitRef { repo: repo.into(), rev: rev.to_owned() };
    let cases: Vec<(String, Option<SourceSpec>)> = vec![
        (p.clone(), ok(SourceSpec::Dir(p.clone().into()))),
        (format!("{p}@main"), ok(git_ref(&p, "main"))),
        (format!("{p}@HEAD~1"), ok(git_ref(&p, "HEAD~1"))),
        (format!("{p}@main@{{1}}"), ok(git_ref(&p, "main@{1}"))),
        (at.clone(), ok(SourceSpec::Dir(at.clone().into()))),
        (format!("{at}@v1"), ok(git_ref(&at, "v1"))),
        (String::new(), None),
        ("@main".to_owned(), None),
        (format!("{p}@"), None),
        (format!("{p}@-p"), None),
        (format!("{p}/missing@main"), None),
        (format!("{p}/missing"), None),
        ("@".to_owned(), None),
    ];
    for (input, want) in cases {
        let got = input.parse::<SourceSpec>();
        match want {
            Some(spec) => assert_eq!(got.expect(&input), spec, "{input:?}"),
            None => assert!(matches!(got, Err(Error::InvalidSource { .. })), "{input:?}: {got:?}"),
        }
    }
}

#[test]
fn test_source_spec_into_source_loads() {
    let (dir, first, _) = repo_with_history();
    let spec: SourceSpec = format!("{}@HEAD~1", dir.path().display()).parse().expect("spec");
    assert_eq!(spec.into_source(&AppConfig::default()).expect("source").load().expect("load"), first);
}

#[test]
fn test_app_load_base_and_load_layer_from_git() {
    let (dir, first, second) = repo_with_history();
    let app = App::new(
        Arc::new(InMemoryLayerStore::new()),
        Arc::new(NeverMerged),
        FakeClock::default(),
        CountingEntropy(0),
        AppConfig::default(),
    )
    .expect("app");
    app.load_base(&git_source(dir.path(), "HEAD~1")).expect("base");
    assert_eq!(app.base(), first);
    let info = app.load_layer("feat/cache", &git_source(dir.path(), "HEAD")).expect("layer");
    assert_eq!(info.change_count, 1);
    assert_eq!(info.state, canvas_core::LifecycleState::Drafting);
    let diagram = app.diagram(None, &["feat/cache".to_owned()]).expect("diagram");
    assert!(diagram.nodes.iter().any(|n| n.node.id.as_str() == "cache"));
    let touched = app.apply_ops("feat/cache", &[Op::RemoveNode { id: id("cache") }]).expect("remove").touched;
    assert_eq!(touched.len(), 1);
    assert_eq!(app.diff("feat/cache").expect("diff").len(), 0);
    assert_eq!(second.nodes.len(), first.nodes.len() + 1);
}

#[test]
fn test_git_ref_source_subdirectory_reads_its_own_canvas() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"]);
    let (root_model, sub_model) = (base_model(), {
        let mut model = base_model();
        model.nodes.remove(&id("flow"));
        model.machines.clear();
        model
    });
    write_canvas(root, &root_model);
    fs::create_dir_all(root.join("pkg/inner")).expect("mkdir");
    write_canvas(&root.join("pkg"), &sub_model);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "both"]);

    assert_eq!(git_source(root, "HEAD").load().expect("root"), root_model);
    assert_eq!(git_source(&root.join("pkg"), "HEAD").load().expect("sub"), sub_model);
    assert_eq!(DirSource::new(root.join("pkg")).load().expect("dir sub"), sub_model, "same view as the working tree");
    assert!(
        matches!(git_source(&root.join("pkg/inner"), "HEAD").load(), Err(Error::MissingCanvas(_))),
        "a subdirectory without its own .canvas never falls back to the root's"
    );
}

#[test]
fn test_git_ref_source_rejects_non_commit_revs() {
    let (dir, ..) = repo_with_history();
    let err = git_source(dir.path(), "HEAD:.canvas").load().expect_err("a tree is not a commit");
    assert!(matches!(err, Error::GitFailed { .. }), "{err:?}");
}

#[test]
fn test_git_ref_source_rejects_invalid_config() {
    let config = AppConfig { git_timeout: std::time::Duration::ZERO, ..AppConfig::default() };
    assert!(matches!(GitRefSource::new(".", "HEAD", &config), Err(Error::InvalidConfig(_))));
    let spec = SourceSpec::Dir(".".into());
    assert!(matches!(spec.into_source(&config), Err(Error::InvalidConfig(_))));
}

#[cfg(unix)]
#[test]
fn test_dir_source_refuses_symlinks() {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir().expect("tempdir");
    fs::write(outside.path().join("secret.json"), "{}").expect("write");

    let file_link = tempfile::tempdir().expect("tempdir");
    write_canvas(file_link.path(), &base_model());
    symlink(outside.path().join("secret.json"), file_link.path().join(".canvas/nodes/evil.json")).expect("link");
    assert!(matches!(DirSource::new(file_link.path()).load(), Err(Error::UnsupportedEntry(_))));

    let dir_link = tempfile::tempdir().expect("tempdir");
    write_canvas(dir_link.path(), &base_model());
    symlink(outside.path(), dir_link.path().join(".canvas/linked")).expect("link");
    assert!(matches!(DirSource::new(dir_link.path()).load(), Err(Error::UnsupportedEntry(_))));

    let root_link = tempfile::tempdir().expect("tempdir");
    let real = tempfile::tempdir().expect("tempdir");
    write_canvas(real.path(), &base_model());
    symlink(real.path().join(".canvas"), root_link.path().join(".canvas")).expect("link");
    assert!(matches!(DirSource::new(root_link.path()).load(), Err(Error::UnsupportedEntry(_))));
}

#[test]
fn test_source_spec_rev_rejections_keep_their_own_reasons() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path().display().to_string();
    let reason = |input: String| match input.parse::<SourceSpec>() {
        Err(Error::InvalidSource { reason, .. }) => reason,
        other => panic!("{input}: {other:?}"),
    };
    let (empty, dash) = (reason(format!("{p}@")), reason(format!("{p}@-p")));
    assert_ne!(empty, dash);
    assert!(empty.contains("empty") && dash.contains("'-'"), "{empty} / {dash}");
}

#[test]
fn test_named_source_parsing_table() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path().display().to_string();
    let named = |name: &str, spec: SourceSpec| Some(NamedSource { name: name.to_owned(), spec });
    let cases: Vec<(String, Option<NamedSource>, &str)> = vec![
        (format!("feat/x={p}"), named("feat/x", SourceSpec::Dir(p.clone().into())), "dir"),
        (
            format!("v1={p}@main"),
            named("v1", SourceSpec::GitRef { repo: p.clone().into(), rev: "main".to_owned() }),
            "git ref",
        ),
        (p.clone(), None, "missing"),
        (format!("=({p})"), None, "bad name"),
        (format!("bad name={p}"), None, "bad name"),
        (format!("../x={p}"), None, "bad name"),
        ("ok=".to_owned(), None, "bad source"),
        ("ok=/no/such/dir".to_owned(), None, "bad source"),
    ];
    for (input, want, failure) in cases {
        let got = input.parse::<NamedSource>();
        match (want, got) {
            (Some(want), Ok(got)) => assert_eq!(got, want, "{input}"),
            (None, Err(err)) => {
                let matches_kind = match failure {
                    "missing" => matches!(err, Error::MissingSeparator(_)),
                    "bad name" => matches!(err, Error::InvalidLayerName { .. }),
                    _ => matches!(err, Error::InvalidSource { .. }),
                };
                assert!(matches_kind, "{input}: {err:?}");
            }
            (want, got) => panic!("{input}: want {want:?}, got {got:?}"),
        }
    }
}

#[test]
fn test_check_unique_names_the_first_duplicate() {
    let parse = |s: &str| s.parse::<NamedSource>().expect("parses");
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path().display().to_string();
    let (a, b) = (parse(&format!("a={p}")), parse(&format!("b={p}")));
    assert!(check_unique(&[]).is_ok());
    assert!(check_unique(&[a.clone(), b.clone()]).is_ok());
    let err = check_unique(&[a.clone(), b.clone(), b, a]).expect_err("duplicate");
    assert!(matches!(err, Error::DuplicateLayer(name) if name == "b"));
}

#[test]
fn test_live_app_loads_base_dir_and_git_layer() {
    let base_dir = tempfile::tempdir().expect("tempdir");
    write_canvas(base_dir.path(), &base_model());
    let (repo, _, second) = repo_with_history();
    let base: SourceSpec = base_dir.path().display().to_string().parse().expect("base");
    let layers: Vec<NamedSource> = vec![
        format!("feat/cache={}@HEAD", repo.path().display()).parse().expect("git layer"),
        format!("same={}", base_dir.path().display()).parse().expect("dir layer"),
    ];

    let app = live_app(&base, &layers, AppConfig::default()).expect("live app");
    assert_eq!(app.base(), base_model());
    let names: Vec<_> = app.layers().expect("layers").into_iter().map(|l| (l.name, l.change_count)).collect();
    assert_eq!(names, [("feat/cache".to_owned(), 1), ("same".to_owned(), 0)]);
    assert_eq!(second.nodes.len(), base_model().nodes.len() + 1);
}

#[test]
fn test_live_app_failures_name_what_failed() {
    let good = tempfile::tempdir().expect("tempdir");
    write_canvas(good.path(), &base_model());
    let empty = tempfile::tempdir().expect("tempdir");
    let base: SourceSpec = good.path().display().to_string().parse().expect("base");
    let named = |name: &str, dir: &Path| format!("{name}={}", dir.display()).parse::<NamedSource>().expect("parses");

    let duplicated = [named("a", good.path()), named("a", good.path())];
    assert!(matches!(live_app(&base, &duplicated, AppConfig::default()), Err(Error::DuplicateLayer(n)) if n == "a"));

    let broken_layer = [named("fine", good.path()), named("broken", empty.path())];
    match live_app(&base, &broken_layer, AppConfig::default()) {
        Err(Error::LayerSource { layer, source }) => {
            assert_eq!(layer, "broken");
            assert!(matches!(*source, Error::MissingCanvas(_)), "{source:?}");
        }
        other => panic!("{:?}", other.err()),
    }

    let empty_base: SourceSpec = empty.path().display().to_string().parse().expect("base");
    assert!(matches!(live_app(&empty_base, &[], AppConfig::default()), Err(Error::BaseSource(_))));

    let bad_config = AppConfig { search_limit: 0, ..AppConfig::default() };
    assert!(matches!(live_app(&base, &[], bad_config), Err(Error::InvalidConfig(_))));
}
