//! `cel backend show` and `backend set`: where the choice is written, what is kept, what is
//! refused, and what is shown. Every run has its own home directory.

mod common;

use std::fs;
use std::path::Path;

use common::{Fixture, Run, cel_with_home, ts_repo};

const ORIGIN: &str = "https://GitHub.com/Acme/Widgets.git";
const KEY: &str = "github.com/Acme/Widgets";

struct World {
    project: Fixture,
    home: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let project = ts_repo();
        project.git(&["remote", "add", "origin", ORIGIN]);
        Self { project, home: tempfile::tempdir().expect("temp dir") }
    }

    fn run(&self, args: &[&str]) -> Run {
        let project = self.project.path().to_str().expect("utf8");
        let mut full = vec!["--project", project];
        full.extend_from_slice(args);
        cel_with_home(self.project.path(), self.home.path(), &full)
    }

    fn user_file(&self) -> std::path::PathBuf {
        self.home.path().join("cel/stores.toml")
    }

    fn project_file(&self) -> std::path::PathBuf {
        self.project.path().join("cel.toml")
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

#[test]
fn test_backend_set_writes_the_user_file_keyed_by_identity_and_keeps_other_entries() {
    let world = World::new();
    fs::create_dir_all(world.user_file().parent().expect("parent")).expect("mkdir");
    fs::write(world.user_file(), "[projects.\"github.com/o/other\"]\nspec = \"in-repo\"\n").expect("seed");

    let set = world.run(&["backend", "set", "local-dir:/srv/models"]);
    assert_eq!(set.code, 0, "{}{}", set.stdout, set.stderr);
    let text = read(&world.user_file());
    assert!(
        text.contains(&format!("[projects.\"{KEY}\"]")) && text.contains("spec = \"local-dir:/srv/models\""),
        "{text}"
    );
    assert!(text.contains("[projects.\"github.com/o/other\"]"), "the other project's entry stays: {text}");

    let show = world.run(&["backend", "show"]);
    assert_eq!(show.code, 0, "{}{}", show.stdout, show.stderr);
    assert!(show.stdout.contains("store: local-dir:/srv/models"), "{}", show.stdout);
    assert!(show.stdout.contains("your stores.toml"), "{}", show.stdout);
    assert!(show.stdout.contains("remote: no"), "{}", show.stdout);

    let again = world.run(&["backend", "set", "hidden-refs:"]);
    assert_eq!(again.code, 0, "{}", again.stderr);
    let text = read(&world.user_file());
    assert_eq!(text.matches(KEY).count(), 1, "one entry per project: {text}");
    assert!(world.run(&["backend", "show"]).stdout.contains("store: hidden-refs\n"));
}

#[test]
fn test_backend_set_committed_writes_cel_toml_without_a_clone_and_wins_over_the_user_file() {
    let world = World::new();
    assert_eq!(world.run(&["backend", "set", "local-dir:/srv/user"]).code, 0);
    let set = world.run(&["backend", "set", "--committed", "sidecar:git@host:team/models.git"]);
    assert_eq!(set.code, 0, "{}{}", set.stdout, set.stderr);
    let text = read(&world.project_file());
    assert!(text.contains("[store]") && text.contains("spec = \"sidecar:git@host:team/models.git\""), "{text}");
    assert!(!text.contains("clone"), "{text}");

    let show = world.run(&["backend", "show"]);
    assert_eq!(show.code, 0, "{}{}", show.stdout, show.stderr);
    assert!(show.stdout.contains("store: sidecar:git@host:team/models.git"), "{}", show.stdout);
    assert!(show.stdout.contains("the project's cel.toml"), "{}", show.stdout);
    assert!(show.stdout.contains("working copy:") && show.stdout.contains("locks: atomic"), "{}", show.stdout);
    assert!(show.stdout.contains("remote: yes"), "{}", show.stdout);
    let home = world.home.path().to_str().expect("utf8");
    assert!(!show.stdout.contains(home), "the working copy path is shortened like every other path: {}", show.stdout);
}

#[test]
fn test_backend_set_refuses_what_it_cannot_open_and_writes_nothing() {
    let world = World::new();
    let table = [
        ("a password", "sidecar:https://user:hunter2@host/x.git"),
        ("an unknown backend", "nope:/x"),
        ("a remote the project lacks", "hidden-refs:upstream"),
        ("a malformed spec", ":x"),
        ("a location the backend refuses", "in-repo:/x"),
    ];
    for (name, spec) in table {
        for committed in [false, true] {
            let mut args = vec!["backend", "set", spec];
            if committed {
                args.push("--committed");
            }
            let run = world.run(&args);
            assert_eq!(run.code, 2, "{name}: {}{}", run.stdout, run.stderr);
            assert!(!run.stderr.contains("hunter2") && !run.stdout.contains("hunter2"), "{name}: {}", run.stderr);
            assert!(!world.user_file().exists() && !world.project_file().exists(), "{name} wrote a file");
        }
    }
}

#[test]
fn test_backend_set_does_not_rewrite_a_file_that_does_not_load() {
    let world = World::new();
    fs::write(world.project_file(), "[store]\nspec = \"in-repo\"\nbogus = 1\n").expect("seed");
    let before = read(&world.project_file());
    let run = world.run(&["backend", "set", "--committed", "local-dir:/x"]);
    assert_eq!(run.code, 2, "{}{}", run.stdout, run.stderr);
    assert_eq!(read(&world.project_file()), before);
}

#[test]
fn test_backend_show_names_the_flag_the_default_and_shortens_home_paths() {
    let world = World::new();
    let default = world.run(&["backend", "show"]);
    assert_eq!(default.code, 0, "{}{}", default.stdout, default.stderr);
    assert!(default.stdout.contains("store: in-repo") && default.stdout.contains("default"), "{}", default.stdout);

    let under_home = format!("local-dir:{}/work/models", world.home.path().display());
    let flagged = world.run(&["--store", &under_home, "backend", "show"]);
    assert_eq!(flagged.code, 0, "{}{}", flagged.stdout, flagged.stderr);
    assert!(flagged.stdout.contains("--store"), "{}", flagged.stdout);
    assert!(flagged.stdout.contains("store: local-dir:work/models"), "{}", flagged.stdout);
    assert!(!flagged.stdout.contains(world.home.path().to_str().expect("utf8")), "{}", flagged.stdout);
}

#[test]
fn test_backend_show_reports_a_store_that_does_not_open_after_the_facts() {
    let world = World::new();
    let blocked = world.project.path().join("blocked");
    fs::write(&blocked, "a file, not a directory").expect("write");
    let spec = format!("local-dir:{}", blocked.display());
    let run = world.run(&["--store", &spec, "backend", "show"]);
    assert_eq!(run.code, 1, "{}{}", run.stdout, run.stderr);
    assert!(run.stdout.contains("store: local-dir"), "{}", run.stdout);
    assert!(run.stderr.contains("does not open"), "{}", run.stderr);
}

#[test]
fn test_backend_set_is_used_by_show_and_status_for_a_project_without_a_url_origin() {
    for origin in ["none", "a local path"] {
        let project = ts_repo();
        let home = tempfile::tempdir().expect("temp dir");
        let bare = tempfile::tempdir().expect("temp dir");
        if origin == "a local path" {
            Fixture::git_at(bare.path(), &["init", "--quiet", "--bare"]);
            project.git(&["remote", "add", "origin", bare.path().to_str().expect("utf8")]);
        }
        let models = bare.path().join("models.git");
        let spec = format!("sidecar:{}", models.display());
        let run = |args: &[&str]| {
            let mut full = vec!["--project", project.path().to_str().expect("utf8")];
            full.extend_from_slice(args);
            cel_with_home(project.path(), home.path(), &full)
        };

        let set = run(&["backend", "set", &spec]);
        assert_eq!(set.code, 0, "{origin}: {}{}", set.stdout, set.stderr);
        let text = read(&home.path().join("cel/stores.toml"));
        assert!(text.contains("[projects.\"path:"), "{origin}: keyed by the path identity: {text}");

        let show = run(&["backend", "show"]);
        assert_eq!(show.code, 0, "{origin}: {}{}", show.stdout, show.stderr);
        assert!(show.stdout.contains("store: sidecar:"), "{origin}: {}", show.stdout);
        assert!(show.stdout.contains("your stores.toml"), "{origin}: {}", show.stdout);

        // The default in-repo store has no remote, so `status` only runs against the chosen sidecar.
        let status = run(&["status"]);
        assert_eq!(status.code, 0, "{origin}: {}{}", status.stdout, status.stderr);
        assert!(status.stdout.contains("sync: not-stored"), "{origin}: {}", status.stdout);
    }
}
