mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{Fixture, cel_in, ts_repo};

const STARTUP_DEADLINE: Duration = Duration::from_secs(30);
const EXIT_DEADLINE: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(50);

/// A free port, found by binding to port 0 and letting go. Another process could take it before
/// the server binds; on a test machine that race is small enough to accept.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn get(port: u16, path: &str) -> Option<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(stream, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").ok()?;
    let mut body = String::new();
    stream.read_to_string(&mut body).ok()?;
    Some(body)
}

fn spawn(repo: &Fixture, port: u16) -> Child {
    Command::new(env!("CARGO_BIN_EXE_cel"))
        .arg("--repo")
        .arg(repo.path())
        .args(["serve", "--bind", &format!("127.0.0.1:{port}")])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cel serve")
}

fn wait_until_serving(child: &mut Child, port: u16) -> String {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("server exited early with {status}");
        }
        if let Some(response) = get(port, "/") {
            return response;
        }
        assert!(started.elapsed() < STARTUP_DEADLINE, "server did not come up");
        std::thread::sleep(POLL);
    }
}

fn wait_for_exit(child: &mut Child) -> std::process::ExitStatus {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(started.elapsed() < EXIT_DEADLINE, "server did not exit");
        std::thread::sleep(POLL);
    }
}

fn signal(child: &Child, name: &str) {
    let status = Command::new("kill").args([&format!("-{name}"), &child.id().to_string()]).status().unwrap();
    assert!(status.success());
}

fn served_repo() -> Fixture {
    let repo = Fixture::new();
    repo.write("a.txt", "x");
    repo.commit("code");
    repo.init_cel();
    repo.node("n1", "module", None, &[]);
    repo.commit("model");
    repo
}

#[test]
fn test_serve_answers_get_and_exits_zero_on_sigterm_and_sigint() {
    for name in ["TERM", "INT"] {
        let repo = served_repo();
        let port = free_port();
        let mut child = spawn(&repo, port);
        let response = wait_until_serving(&mut child, port);
        assert!(response.starts_with("HTTP/1.1 200"), "{name}: {response}");
        signal(&child, name);
        let status = wait_for_exit(&mut child);
        assert_eq!(status.code(), Some(0), "{name}");
    }
}

#[test]
fn test_serve_rejects_bad_options_with_exit_two() {
    let repo = served_repo();
    for args in
        [&["serve", "--poll-interval", "0"][..], &["serve", "--poll-interval", "x"], &["serve", "--bind", "nope"]]
    {
        let run = repo.cel(args);
        assert_eq!(run.code, 2, "{args:?}: {}", run.stderr);
    }
}

#[test]
fn test_serve_without_a_default_branch_fails_to_start() {
    let repo = Fixture::new();
    repo.write("a.txt", "x");
    repo.git(&["switch", "-q", "-c", "topic"]);
    repo.commit("code");
    let run = repo.cel(&["serve", "--bind", &format!("127.0.0.1:{}", free_port())]);
    assert_eq!(run.code, 2, "{}", run.stderr);
}

#[test]
fn test_serve_over_a_chosen_store_shows_it_in_the_header() {
    let repo = ts_repo();
    let models = tempfile::tempdir().expect("temp dir");
    let spec = format!("local-dir:{}", models.path().display());
    let init = cel_in(repo.path(), &["--store", &spec, "init"]);
    assert_eq!(init.code, 0, "{}", init.stderr);
    assert!(!repo.path().join(".cel").exists(), "the model went to the store");

    let home = tempfile::tempdir().expect("temp dir");
    let port = free_port();
    let mut child = Command::new(env!("CARGO_BIN_EXE_cel"))
        .current_dir(repo.path())
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("XDG_DATA_HOME", home.path())
        .args(["--store", &spec, "serve", "--bind", &format!("127.0.0.1:{port}")])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cel serve");
    let response = wait_until_serving(&mut child, port);
    assert!(response.contains(r#"<span id="store""#) && response.contains("local-dir"), "{response}");
    signal(&child, "TERM");
    assert_eq!(wait_for_exit(&mut child).code(), Some(0));
}

#[test]
#[ignore = "needs cel-server's --registry flag, which lands with the multi-project server"]
fn test_serve_all_serves_the_registry_and_exits_zero_on_sigterm() {
    let repo = served_repo();
    let home = tempfile::tempdir().unwrap();
    let port = free_port();
    // The model exists already, so init reports that (exit 1) and still registers the project.
    assert_eq!(common::cel_with_home(repo.path(), home.path(), &["init", "--name", "served"]).code, 1);
    let mut child = Command::new(env!("CARGO_BIN_EXE_cel"))
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .args(["serve", "--all", "--bind", &format!("127.0.0.1:{port}")])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cel serve --all");
    let response = wait_until_serving(&mut child, port);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(get(port, "/p/served/").is_some_and(|r| r.starts_with("HTTP/1.1 200")));
    signal(&child, "TERM");
    assert_eq!(wait_for_exit(&mut child).code(), Some(0));
}
