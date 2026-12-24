//! A throwaway git repository and a way to run the built `cel` binary against it.

#![allow(dead_code, reason = "each test binary uses a different subset of these helpers")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use cel_extract::{GitConfig, run_git};
use serde_json::{Value, json};
use tempfile::TempDir;

pub struct Fixture {
    dir: TempDir,
}

/// What a `cel` run printed and how it ended.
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
    /// Makes this the repository of a project whose codebases `api` and `web` are its folders `server`
    /// and `apps/web`, and names a codebase in the first code ref of each of `refs`.
    #[allow(dead_code)]
    pub fn list_two_folders(&self, refs: &[(&str, &str)]) {
        const REPO: &str = "https://h/shop";
        let edit = |path: &str, change: &dyn Fn(&mut serde_json::Value)| {
            let mut value = serde_json::from_str(&std::fs::read_to_string(self.path().join(path)).unwrap()).unwrap();
            change(&mut value);
            self.write(path, &format!("{}\n", serde_json::to_string_pretty(&value).unwrap()));
        };
        self.git(&["remote", "add", "origin", REPO]);
        edit(".cel/cel.json", &|v| {
            v["format_version"] = 2.into();
            v["codebases"] = serde_json::json!([
                {"name": "api", "repo": REPO, "folder": "server"},
                {"name": "web", "repo": REPO, "folder": "apps/web"},
            ]);
        });
        for (node, codebase) in refs {
            edit(&format!(".cel/nodes/{node}.json"), &|v| v["code_refs"][0]["codebase"] = (*codebase).into());
        }
    }

    /// Gives this repository, the codebase `web` of `https://h/web`, the empty model of a project
    /// whose other codebase is `api`, in a store outside `.cel/`.
    #[allow(dead_code)]
    pub fn share_model_with_api(&self) {
        let codebases = serde_json::json!([
            {"name": "api", "repo": "https://h/api"},
            {"name": "web", "repo": "https://h/web"},
        ]);
        let codebases: Vec<cel_core::Codebase> = serde_json::from_value(codebases).unwrap();
        let spec = format!("local-dir:{}", self.path().join("models").display());
        cel_app::start_model(self.path(), &spec.parse().unwrap(), "shop", &codebases).unwrap();
        self.write("cel.toml", "[store]\nspec = \"local-dir:models\"\n");
        self.git(&["remote", "add", "origin", "https://h/web"]);
    }

    /// The repository with the store its `cel.toml` chooses, as the commands open it.
    #[allow(dead_code)]
    pub fn opened(&self) -> cel_cli::Repo {
        let services = cel_app::Services::system().unwrap();
        cel_cli::Repo::open_resolved(self.path(), None, None, &cel_app::StoreEnv::default(), services).unwrap()
    }

    /// The node `id` of the stored model.
    #[allow(dead_code)]
    pub fn stored_node(&self, id: &str) -> cel_core::Node {
        let files = self.opened().working_model().unwrap().expect("a model").files;
        let model = cel_core::deserialize_cel(&files).unwrap().cel.model;
        model.nodes.into_values().find(|node| node.id.as_str() == id).unwrap_or_else(|| panic!("no node {id}"))
    }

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

    pub fn cel(&self, args: &[&str]) -> Run {
        run_in(self.path(), args)
    }

    /// Writes `.cel/nodes/<id>.json`.
    pub fn node(&self, id: &str, kind: &str, parent: Option<&str>, code_refs: &[(&str, &str)]) -> &Self {
        let refs: Vec<Value> = code_refs.iter().map(|(path, symbol)| json!({"path": path, "symbol": symbol})).collect();
        let node = json!({
            "id": id, "kind": kind, "name": id, "parent_id": parent, "tags": [], "contract": "", "code_refs": refs
        });
        self.write(
            &format!(".cel/nodes/{id}.json"),
            &format!("{}\n", serde_json::to_string_pretty(&node).expect("json")),
        )
    }

    /// Runs `cel init` and fails the test when it does not succeed.
    pub fn init_cel(&self) -> &Self {
        let run = self.cel(&["init"]);
        assert_eq!(run.code, 0, "init: {}", run.stderr);
        self
    }
}

/// Runs `cel --repo <repo>` with `HOME` and the XDG directories pointing at an empty directory, so
/// neither the user's stores.toml nor their project registry (which `cel init` writes) is touched.
pub fn run_in(repo: &Path, args: &[&str]) -> Run {
    let empty_home = tempfile::tempdir().expect("temp dir");
    let out = Command::new(env!("CARGO_BIN_EXE_cel"))
        .env("HOME", empty_home.path())
        .env("XDG_CONFIG_HOME", empty_home.path())
        .env("XDG_DATA_HOME", empty_home.path())
        .arg("--repo")
        .arg(repo)
        .args(args)
        .output()
        .expect("run cel");
    Run {
        code: out.status.code().expect("cel exited by signal"),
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

/// Runs `cel` from `cwd` with `args` verbatim, so flags are the test's to choose. `HOME` and
/// the XDG directories point at an empty directory: the user's own stores.toml must not matter.
pub fn cel_in(cwd: &Path, args: &[&str]) -> Run {
    let empty_home = tempfile::tempdir().expect("temp dir");
    cel_with_home(cwd, empty_home.path(), args)
}

/// Like `cel_in`, with `home` as `HOME` and both XDG directories, so a test can look at what
/// the run put there.
pub fn cel_with_home(cwd: &Path, home: &Path, args: &[&str]) -> Run {
    cel_with_env(cwd, home, &[], args)
}

/// Like `cel_with_home`, with `env` set on top of the inherited environment; the AWS variables the
/// object-store reads are removed first, so the machine's own credentials never reach a test.
pub fn cel_with_env(cwd: &Path, home: &Path, env: &[(&str, &str)], args: &[&str]) -> Run {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cel"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("AWS_") {
            command.env_remove(&name);
        }
    }
    let out = command
        .current_dir(cwd)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("XDG_DATA_HOME", home)
        .envs(env.iter().copied())
        .args(args)
        .output()
        .expect("run cel");
    Run {
        code: out.status.code().expect("cel exited by signal"),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}
