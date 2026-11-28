//! A throwaway git repository and a way to run the built `canvas` binary against it.

#![allow(dead_code, reason = "each test binary uses a different subset of these helpers")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use canvas_extract::{GitConfig, run_git};
use serde_json::{Value, json};
use tempfile::TempDir;

pub struct Fixture {
    dir: TempDir,
}

/// What a `canvas` run printed and how it ended.
pub struct Run {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {}", self.stdout))
    }
}

impl Fixture {
    pub fn new() -> Self {
        let fixture = Self { dir: tempfile::tempdir().expect("temp dir") };
        fixture.git(&["init", "-q", "-b", "main"]);
        fixture
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn git(&self, args: &[&str]) -> String {
        Self::git_at(self.path(), args)
    }

    /// Runs git in any directory with a throwaway identity.
    pub fn git_at(dir: &Path, args: &[&str]) -> String {
        let mut full = vec!["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"];
        full.extend_from_slice(args);
        let out = run_git(dir, &full, &GitConfig::default()).unwrap_or_else(|e| panic!("git {args:?}: {e}"));
        String::from_utf8(out).expect("git output is UTF-8")
    }

    pub fn write(&self, path: &str, body: &str) -> &Self {
        let full = self.path().join(path);
        fs::create_dir_all(full.parent().expect("parent")).expect("create dir");
        fs::write(full, body).expect("write file");
        self
    }

    pub fn commit(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
        self.git(&["rev-parse", "HEAD"]).trim().to_string()
    }

    pub fn canvas(&self, args: &[&str]) -> Run {
        run_in(self.path(), args)
    }

    /// Writes `.canvas/nodes/<id>.json`.
    pub fn node(&self, id: &str, kind: &str, parent: Option<&str>, code_refs: &[(&str, &str)]) -> &Self {
        let refs: Vec<Value> = code_refs.iter().map(|(path, symbol)| json!({"path": path, "symbol": symbol})).collect();
        let node = json!({
            "id": id, "kind": kind, "name": id, "parent_id": parent, "tags": [], "contract": "", "code_refs": refs
        });
        self.write(
            &format!(".canvas/nodes/{id}.json"),
            &format!("{}\n", serde_json::to_string_pretty(&node).expect("json")),
        )
    }

    /// Runs `canvas init` and fails the test when it does not succeed.
    pub fn init_canvas(&self) -> &Self {
        let run = self.canvas(&["init"]);
        assert_eq!(run.code, 0, "init: {}", run.stderr);
        self
    }
}

pub fn run_in(repo: &Path, args: &[&str]) -> Run {
    let out =
        Command::new(env!("CARGO_BIN_EXE_canvas")).arg("--repo").arg(repo).args(args).output().expect("run canvas");
    Run {
        code: out.status.code().expect("canvas exited by signal"),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

pub fn golden(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(name)
}

/// A repository with one commit of TypeScript, a fixture for the store tests.
pub fn ts_repo() -> Fixture {
    let repo = Fixture::new();
    repo.write("package.json", "{\"name\": \"@acme/widgets\"}\n").write("src/a.ts", "export const a = 1;\n");
    repo.commit("fixture");
    repo
}

/// Runs `canvas` from `cwd` with `args` verbatim, so flags are the test's to choose. `HOME` and
/// the XDG directories point at an empty directory: the user's own stores.toml must not matter.
pub fn canvas_in(cwd: &Path, args: &[&str]) -> Run {
    let empty_home = tempfile::tempdir().expect("temp dir");
    canvas_with_home(cwd, empty_home.path(), args)
}

/// Like `canvas_in`, with `home` as `HOME` and both XDG directories, so a test can look at what
/// the run put there.
pub fn canvas_with_home(cwd: &Path, home: &Path, args: &[&str]) -> Run {
    let out = Command::new(env!("CARGO_BIN_EXE_canvas"))
        .current_dir(cwd)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("XDG_DATA_HOME", home)
        .args(args)
        .output()
        .expect("run canvas");
    Run {
        code: out.status.code().expect("canvas exited by signal"),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}
