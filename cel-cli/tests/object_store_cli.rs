//! The object-store backend from the command line, where no developer pair is needed: choosing it
//! without credentials, what `backend show` and the errors reveal, the CI flow from a fresh clone, and
//! an endpoint nobody listens on. Every bucket is the in-process S3 test server.

mod common;
#[allow(dead_code, reason = "each test binary uses a different subset of the test server")]
#[path = "../../cel-app/tests/common/s3_server.rs"]
mod s3_server;

use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::time::{Duration, Instant};

use common::{Fixture, Run, cel_with_env, ts_repo};
use s3_server::S3Server;

const BUCKET: &str = "cel-models";
const ORIGIN: &str = "https://github.com/acme/widgets.git";
/// Values no output may contain.
const KEY_ID: &str = "AKIADISTINCTIVEKEYID";
const SECRET: &str = "distinctive-secret-access-key";
const SESSION_TOKEN: &str = "distinctive-session-token";
const CREDENTIALS: [(&str, &str); 3] =
    [("AWS_ACCESS_KEY_ID", KEY_ID), ("AWS_SECRET_ACCESS_KEY", SECRET), ("AWS_SESSION_TOKEN", SESSION_TOKEN)];
/// The longest an unreachable endpoint may take to be reported: the retries of the defaults add up to
/// about a second, so this only fails when something waits on a timeout.
const UNREACHABLE_BUDGET: Duration = Duration::from_secs(15);

fn spec_for(endpoint: &str) -> String {
    format!("object-store:s3://{BUCKET}/models?endpoint={endpoint}&path_style=true&allow_http=true")
}

/// A project with an origin, a home directory and the environment its runs carry.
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

    fn run_with(&self, env: &[(&str, &str)], args: &[&str]) -> Run {
        run_project(self.project.path(), self.home.path(), env, args)
    }

    fn run(&self, args: &[&str]) -> Run {
        self.run_with(&CREDENTIALS, args)
    }

    fn ok(&self, args: &[&str]) -> Run {
        let run = self.run(args);
        assert_eq!(run.code, 0, "{args:?}: {}{}", run.stdout, run.stderr);
        run
    }
}

fn run_project(project: &Path, home: &Path, env: &[(&str, &str)], args: &[&str]) -> Run {
    let mut full = vec!["--project", project.to_str().expect("utf8")];
    full.extend_from_slice(args);
    cel_with_env(project, home, env, &full)
}

fn assert_no_secret(what: &str, run: &Run) {
    for secret in [KEY_ID, SECRET, SESSION_TOKEN] {
        assert!(!run.stdout.contains(secret) && !run.stderr.contains(secret), "{what}: {}{}", run.stdout, run.stderr);
    }
}

#[test]
fn test_object_store_cli_backend_set_needs_no_credentials_and_a_fetch_names_the_missing_ones() {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let world = World::new();
    let spec = spec_for(&server.endpoint());

    let set = world.run_with(&[], &["backend", "set", &spec]);
    assert_eq!(set.code, 0, "{}{}", set.stdout, set.stderr);
    assert!(set.stdout.contains("store set to object-store:s3://cel-models/models"), "{}", set.stdout);
    let show = world.run_with(&[], &["backend", "show"]);
    assert_eq!(show.code, 0, "{}{}", show.stdout, show.stderr);
    assert!(show.stdout.contains("locks: explicit") && show.stdout.contains("remote: yes"), "{}", show.stdout);

    let fetch = world.run_with(&[], &["status", "--fetch"]);
    assert_eq!(fetch.code, 2, "{}{}", fetch.stdout, fetch.stderr);
    assert!(
        fetch.stderr.contains("AWS_ACCESS_KEY_ID") && fetch.stderr.contains("AWS_SECRET_ACCESS_KEY"),
        "{}",
        fetch.stderr
    );
    assert!(server.request_count() == 0, "nothing was sent without credentials: {:?}", server.requests());

    let half = world.run_with(&[("AWS_ACCESS_KEY_ID", KEY_ID)], &["status", "--fetch"]);
    assert_eq!(half.code, 2, "{}{}", half.stdout, half.stderr);
    assert_no_secret("half a credential", &half);
}

#[test]
fn test_object_store_cli_backend_show_reveals_no_credential() {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let world = World::new();
    world.ok(&["backend", "set", &spec_for(&server.endpoint())]);
    let show = world.ok(&["backend", "show"]);
    assert!(show.stdout.contains("store: object-store:s3://cel-models/models"), "{}", show.stdout);
    assert!(show.stdout.contains("your stores.toml"), "{}", show.stdout);
    assert_no_secret("backend show", &show);
    for args in [&["status", "--fetch"][..], &["pull"], &["push"]] {
        assert_no_secret(&format!("{args:?}"), &world.run(args));
    }
    let user_file = fs::read_to_string(world.home.path().join("cel/stores.toml")).expect("stores.toml");
    assert!(!user_file.contains(KEY_ID) && !user_file.contains(SECRET), "{user_file}");
}

#[test]
fn test_object_store_cli_committed_choice_writes_only_the_spec() {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let world = World::new();
    let spec = spec_for(&server.endpoint());
    world.ok(&["backend", "set", "--committed", &spec]);
    world.ok(&["init"]);
    world.ok(&["push"]);
    let text = fs::read_to_string(world.project.path().join("cel.toml")).expect("cel.toml");
    assert!(text.contains(&format!("spec = \"{spec}\"")), "{text}");
    for secret in [KEY_ID, SECRET, SESSION_TOKEN] {
        assert!(!text.contains(secret), "{text}");
    }
    assert_eq!(text.lines().filter(|line| line.contains('=')).count(), 1, "nothing but the spec: {text}");
    assert!(world.ok(&["backend", "show"]).stdout.contains("the project's cel.toml"));
}

#[test]
fn test_object_store_cli_a_fresh_ci_clone_pulls_then_checks_from_cel_toml_alone() {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let author = World::new();
    author.ok(&["backend", "set", "--committed", &spec_for(&server.endpoint())]);
    author.ok(&["init"]);
    author.ok(&["push"]);
    author.project.commit("choose the object-store");

    let parent = tempfile::tempdir().expect("temp dir");
    let clone = parent.path().join("ci");
    Fixture::git_at(
        parent.path(),
        &["clone", "-q", author.project.path().to_str().expect("utf8"), clone.to_str().expect("utf8")],
    );
    Fixture::git_at(&clone, &["remote", "set-url", "origin", ORIGIN]);
    Fixture::git_at(&clone, &["checkout", "-q", "--detach"]);
    assert!(!clone.join(".cel").exists(), "a fresh checkout holds no model");
    let home = tempfile::tempdir().expect("temp dir");

    let pull = run_project(&clone, home.path(), &CREDENTIALS, &["--branch", "main", "pull"]);
    assert_eq!(pull.code, 0, "{}{}", pull.stdout, pull.stderr);
    assert!(pull.stdout.contains("took the remote's model"), "{}", pull.stdout);
    let check = run_project(&clone, home.path(), &CREDENTIALS, &["--branch", "main", "check", "--ci", "--rules"]);
    assert_eq!(check.code, 0, "{}{}", check.stdout, check.stderr);
    assert!(!clone.join(".cel").exists(), "the model stays in the store, not the checkout");
}

#[test]
fn test_object_store_cli_check_in_ci_never_contacts_the_bucket() {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let world = World::new();
    world.ok(&["backend", "set", &spec_for(&server.endpoint())]);
    world.ok(&["init"]);
    world.ok(&["push"]);

    let before = server.request_count();
    let check = world.ok(&["--branch", "main", "check", "--ci", "--rules"]);
    assert_eq!(server.request_count(), before, "check --ci sent: {:?}\n{}", server.requests(), check.stdout);
}

#[test]
fn test_object_store_cli_a_refused_bucket_shows_no_credential_in_status_pull_or_push() {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let world = World::new();
    world.ok(&["backend", "set", &spec_for(&server.endpoint())]);
    world.ok(&["init"]);
    world.ok(&["push"]);
    server.fail_prefix("", 403);

    for args in [&["status", "--fetch"][..], &["pull"], &["push"]] {
        let run = world.run(args);
        assert_ne!(run.code, 0, "{args:?} reached a refused bucket: {}{}", run.stdout, run.stderr);
        assert_no_secret(&format!("{args:?}"), &run);
    }
}

#[test]
fn test_object_store_cli_an_endpoint_nobody_listens_on_is_reported_as_unavailable() {
    let closed = TcpListener::bind("127.0.0.1:0").expect("bind").local_addr().expect("addr").port();
    let world = World::new();
    world.ok(&["backend", "set", &spec_for(&format!("http://127.0.0.1:{closed}"))]);
    let started = Instant::now();
    let fetch = world.run(&["status", "--fetch"]);
    assert!(started.elapsed() < UNREACHABLE_BUDGET, "took {:?}", started.elapsed());
    assert_eq!(fetch.code, 2, "{}{}", fetch.stdout, fetch.stderr);
    assert!(fetch.stderr.contains("s3://cel-models/models"), "{}", fetch.stderr);
    assert!(fetch.stderr.contains("unavailable") || fetch.stderr.contains("could not be reached"), "{}", fetch.stderr);
    assert_no_secret("unreachable endpoint", &fetch);
}

#[test]
fn test_object_store_cli_init_keeps_the_worktree_clean_and_never_overwrites() {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let world = World::new();
    world.ok(&["backend", "set", &spec_for(&server.endpoint())]);
    world.ok(&["init"]);
    assert_eq!(world.project.git(&["status", "--porcelain"]), "", "nothing in the worktree");
    assert!(!world.project.path().join(".cel").exists());
    assert_eq!(server.request_count(), 0, "a local init sends nothing: {:?}", server.requests());

    let again = world.run(&["init"]);
    assert_eq!(again.code, 1, "init never overwrites a stored model: {}", again.stderr);
}

#[test]
fn test_object_store_cli_check_warns_when_the_model_describes_older_code() {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let world = World::new();
    world.ok(&["backend", "set", &spec_for(&server.endpoint())]);
    world.ok(&["init"]);
    let described = world.project.git(&["rev-parse", "HEAD"]).trim().to_owned();
    world.project.write("src/b.ts", "export const b = 2;\n");
    let head = world.project.commit("more code");

    let check = world.ok(&["check"]);
    let want = format!("model describes {}, code is at {} (1 commits later)", &described[..8], &head[..8]);
    assert!(check.stdout.contains(&want) && check.stdout.contains("stale-model"), "{}", check.stdout);
}

#[test]
fn test_object_store_cli_a_detached_head_needs_a_branch() {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let world = World::new();
    world.ok(&["backend", "set", &spec_for(&server.endpoint())]);
    world.project.git(&["checkout", "-q", "--detach"]);
    let run = world.run(&["status"]);
    assert_eq!(run.code, 2, "{}{}", run.stdout, run.stderr);
    assert!(run.stderr.contains("--branch"), "{}", run.stderr);
}
