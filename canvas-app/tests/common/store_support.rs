//! Fixtures the store tests share: scratch repositories, branch names and model file sets.

use std::collections::BTreeMap;
use std::path::Path;

use canvas_app::{AppConfig, BranchName, CanvasFiles, GitRepo, RepoConfig};
use canvas_core::{Canvas, Conventions, ExtractSettings, Manifest, Project, Vocabulary, serialize_canvas};
use canvas_extract::{GitConfig, run_git};

use super::base_model;

pub fn scratch_git() -> (tempfile::TempDir, GitRepo) {
    let dir = tempfile::tempdir().expect("temp dir");
    run_git(dir.path(), &["init", "-q", "-b", "main"], &GitConfig::default()).expect("git init");
    let repo = GitRepo::new(dir.path(), &AppConfig::default(), &RepoConfig::default()).expect("repo");
    (dir, repo)
}

/// Runs git in `dir` with a throwaway identity and returns its trimmed output.
pub fn git_in(dir: &Path, args: &[&str]) -> String {
    let mut full = vec!["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"];
    full.extend_from_slice(args);
    let out = run_git(dir, &full, &GitConfig::default()).unwrap_or_else(|e| panic!("git {args:?}: {e}"));
    String::from_utf8(out).expect("utf8").trim().to_owned()
}

/// Commits a new file `name` on the current branch of the repository at `dir`.
pub fn commit_file(dir: &Path, name: &str) -> String {
    std::fs::write(dir.join(name), name).expect("write");
    git_in(dir, &["add", name]);
    git_in(dir, &["commit", "-q", "-m", name]);
    git_in(dir, &["rev-parse", "HEAD"])
}

pub fn branch(name: &str) -> BranchName {
    BranchName::new(name).expect("test branch names are valid")
}

fn canvas(guide: &str, model: canvas_core::Model) -> Canvas {
    let project = Project { name: "demo".to_owned(), description: String::new(), default_branch: None };
    let vocabulary =
        Vocabulary { node_kinds: Vec::new(), edge_kinds: Vec::new(), areas: Vec::new(), levels: Vec::new() };
    let extract = ExtractSettings { languages: Vec::new(), include: Vec::new(), exclude: Vec::new() };
    Canvas {
        manifest: Some(Manifest::new(project, vocabulary, Conventions::default(), extract).expect("manifest")),
        guide: Some(guide.to_owned()),
        model,
        rules: BTreeMap::new(),
    }
}

/// A model whose guide is `guide`: different guides, different files.
pub fn model_files(guide: &str) -> CanvasFiles {
    serialize_canvas(&canvas(guide, canvas_core::Model::new())).expect("serialize")
}

/// Like `model_files`, with nodes, edges and a statechart, so the tree has nested directories.
pub fn model_files_with_elements(guide: &str) -> CanvasFiles {
    serialize_canvas(&canvas(guide, base_model())).expect("serialize")
}
