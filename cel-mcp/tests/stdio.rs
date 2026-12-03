//! Runs the built binary and checks what a real MCP host sees.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_cel-mcp");
const WAIT: Duration = Duration::from_secs(10);

fn base_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("scratch dir");
    std::fs::create_dir(dir.path().join(".cel")).expect("create .cel");
    dir
}

struct Server {
    child: Child,
    frames: mpsc::Receiver<String>,
}

fn spawn(base: &Path) -> Server {
    let mut child = Command::new(BIN)
        .arg("--base")
        .arg(base)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn cel-mcp");
    let stdout = child.stdout.take().expect("stdout");
    let (tx, frames) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line.expect("stdout line")).is_err() {
                return;
            }
        }
    });
    Server { child, frames }
}

impl Server {
    fn send(&mut self, frame: &Value) {
        let stdin = self.child.stdin.as_mut().expect("stdin");
        writeln!(stdin, "{frame}").expect("write frame");
        stdin.flush().expect("flush");
    }

    fn frame(&self) -> Value {
        let line = self.frames.recv_timeout(WAIT).expect("a frame within the deadline");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {line}"))
    }

    fn exit_status(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                return status;
            }
            assert!(Instant::now() < deadline, "process did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn handshake(&mut self) {
        self.send(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}}));
        let reply = self.frame();
        assert_eq!(reply["id"], 1);
        assert_eq!(reply["result"]["instructions"], cel_mcp::INSTRUCTIONS);
        self.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    }
}

#[test]
fn test_stdio_stdout_carries_only_mcp_frames() {
    let dir = base_dir();
    let mut server = spawn(dir.path());
    server.handshake();
    server.send(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
    let reply = server.frame();
    assert_eq!(reply["jsonrpc"], "2.0");
    assert_eq!(reply["id"], 2);
    assert_eq!(reply["result"]["tools"].as_array().expect("tools").len(), 25);
    drop(server.child.stdin.take());
    assert!(server.exit_status().success(), "EOF is a clean exit");
}

#[test]
fn test_stdio_bad_layer_argument_exits_non_zero() {
    let dir = base_dir();
    let cases: [&[&str]; 2] = [&["--layer", "no-separator"], &["--layer", "x=/definitely/not/a/dir"]];
    for extra in cases {
        let status = Command::new(BIN)
            .arg("--base")
            .arg(dir.path())
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("run");
        assert!(!status.success(), "{extra:?}");
    }
}

#[test]
fn test_stdio_sigterm_exits_cleanly() {
    let dir = base_dir();
    let mut server = spawn(dir.path());
    server.handshake();
    let pid = server.child.id().to_string();
    let killed = Command::new("kill").args(["-TERM", &pid]).status().expect("kill");
    assert!(killed.success());
    assert!(server.exit_status().success(), "SIGTERM is a clean exit");
}
