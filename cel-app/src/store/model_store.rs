//! The interface every model store implements.

use std::path::PathBuf;
use std::sync::Arc;

use cel_core::Manifest;

use super::layers::LayerStore;
use super::remote::RemoteState;
use super::types::{
    BackendId, BranchName, CelFiles, ContentId, ModelAt, ProjectIdentity, Revision, StoredModel, WriteRequest,
};
use crate::error::Error;
use crate::repo::{GitRepo, LoadedCel, check_repo_path, load_cel};

/// Directory every model file lives under, in every store.
pub(crate) const CEL_PREFIX: &str = ".cel/";

/// Where a project's architecture model is kept, one model per branch.
///
/// Contract: files that come back have passed the same checks as `read_cel_dir` (regular
/// UTF-8 files only) but callers still parse them. `write` checks every key and that the whole
/// set loads as a model, before touching storage; it is atomic with its `Expected` check, so a
/// failed check (`StaleModel`, `ModelExists`) changes nothing; and writing what is already
/// stored changes nothing and returns the current revision.
pub trait ModelStore: Send + Sync {
    fn backend(&self) -> BackendId;

    /// Where the model is kept. Untrusted text: callers escape and shorten it.
    fn location(&self) -> &str;

    /// Whether the store records a `StateMeta` with each model. When it does not, callers skip
    /// building one.
    fn keeps_meta(&self) -> bool;

    /// Whether the store's refs (models and layer records) live in the project's own repository,
    /// so that fetching the project's remote has to carry them. Stores in a place of their own (a
    /// sidecar, a directory) fetch from there.
    fn refs_in_project(&self) -> bool;

    /// Whether the model is the project's own checked-out `.cel/`, versioned with the code: it
    /// then needs no branch name to be addressed (a detached `HEAD` works), and any project
    /// revision names a model (`ModelAt::ProjectRev`).
    fn tracks_checkout(&self) -> bool;

    /// Whether a branch that has no model yet starts from the base branch's model, which the first
    /// write then copies under the new branch.
    fn forks_base_model(&self) -> bool;

    /// The git repository the models are kept in, when it is known by a URL. `None` for a store
    /// that keeps them elsewhere, or in a repository without one.
    fn repository(&self) -> Result<Option<ProjectIdentity>, Error> {
        Ok(None)
    }

    /// Branches that hold a model, sorted.
    fn branches(&self) -> Result<Vec<BranchName>, Error>;

    /// The content id of the model at `at`, without reading its files when the store can tell
    /// cheaply; `None` when there is no model there.
    fn content_at(&self, at: &ModelAt<'_>) -> Result<Option<ContentId>, Error>;

    /// The model at `at`, or `None` when there is none.
    fn read(&self, at: &ModelAt<'_>) -> Result<Option<StoredModel>, Error>;

    /// Stores `req.files` as the model of `req.branch` and returns its revision.
    fn write(&self, req: &WriteRequest<'_>) -> Result<Revision, Error>;

    /// Removes the model of `branch` if it is still at `expected`. Fails with `NoStoredModel`
    /// when there is none and `StaleModel` when it moved on. `when_ms` is the caller's clock, as in
    /// `WriteRequest`.
    fn delete(&self, branch: &BranchName, expected: &Revision, when_ms: u64) -> Result<(), Error>;

    /// Where the records of this store's layers are kept, so that they travel with its models: the
    /// store's own repository for the git-held backends, a directory next to the models for
    /// local-dir. May create what holds them (a sidecar's working copy, a local-dir's marker),
    /// because a record is about to be written.
    fn layer_store(&self) -> Result<Arc<dyn LayerStore>, Error>;

    /// The directory of this machine the store keeps plans and releases in, ready to be written to;
    /// `None` for a store that has no place for them, whose plans stay in the project's git
    /// directory.
    fn plans_dir(&self) -> Result<Option<PathBuf>, Error> {
        Ok(None)
    }

    /// The store's link to a remote; `None` for a store that keeps its models in one place only
    /// (pull and push then fail with `NoRemote`).
    fn remote(&self) -> Option<&dyn RemoteState> {
        None
    }
}

/// Checks a file set before it is stored: every key is a safe `.cel/` path and the set loads
/// as a model. For implementers of `ModelStore::write`.
pub fn check_cel_files(files: &CelFiles) -> Result<(), Error> {
    load_checked(files).map(|_| ())
}

/// `check_cel_files`, and that `store` may hold the model; see `check_store_place`.
pub(super) fn check_write(store: &dyn ModelStore, files: &CelFiles) -> Result<(), Error> {
    match load_checked(files)?.manifest {
        Some(manifest) => check_store_place(store, &manifest),
        None => Ok(()),
    }
}

/// Fails with `StoreInCodebase` when the codebases of `manifest` are in several repositories and
/// `store` keeps the model inside one of them: its branches are then branches of that one alone,
/// and cannot stand for work in the others.
pub fn check_store_place(store: &dyn ModelStore, manifest: &Manifest) -> Result<(), Error> {
    let repositories: Vec<_> = manifest
        .codebases()
        .iter()
        .map(|codebase| Ok((ProjectIdentity::from_remote_url(&codebase.repo)?, &codebase.name)))
        .collect::<Result<_, Error>>()?;
    let several = repositories.iter().any(|(repository, _)| *repository != repositories[0].0);
    if !several {
        return Ok(());
    }
    let place = store.repository()?;
    match repositories.iter().find(|(repository, _)| Some(repository) == place.as_ref()) {
        Some((_, codebase)) => {
            Err(Error::StoreInCodebase { store: store.backend().to_string(), codebase: (*codebase).clone() })
        }
        None => Ok(()),
    }
}

/// The identity of the repository `project` was cloned from; `None` without an `origin` that is a
/// URL.
pub(super) fn origin_identity(project: &GitRepo) -> Result<Option<ProjectIdentity>, Error> {
    Ok(project.origin_url()?.and_then(|origin| ProjectIdentity::from_remote_url(&origin).ok()))
}

fn load_checked(files: &CelFiles) -> Result<LoadedCel, Error> {
    for path in files.keys() {
        check_repo_path(path)?;
        if !path.starts_with(CEL_PREFIX) {
            return Err(Error::InvalidPath { path: path.clone(), reason: "must be under .cel/" });
        }
    }
    load_cel(files)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cel_core::{Cel, Codebase, Conventions, ExtractSettings, Model, Project, Vocabulary, serialize_cel};
    use cel_extract::CancelFlag;

    use super::*;
    use crate::checkout::init_project;
    use crate::config::{AppConfig, RepoConfig};
    use crate::store::types::Expected;
    use crate::store::{InRepoStore, Services, hidden_refs, sidecar};

    fn manifest(codebases: &[(&str, &str, Option<&str>)]) -> Manifest {
        let project = Project { name: "shop".to_owned(), description: String::new(), default_branch: None };
        let codebases = codebases.iter().map(|(name, repo, folder)| Codebase {
            name: (*name).to_owned(),
            repo: (*repo).to_owned(),
            default_branch: None,
            folder: folder.map(str::to_owned),
            description: String::new(),
        });
        Manifest::new(project, Vocabulary::default(), Conventions::default(), ExtractSettings::default())
            .and_then(|manifest| manifest.with_codebases(codebases.collect()))
            .expect("manifest")
    }

    #[test]
    fn test_a_store_inside_a_codebase_is_refused_only_across_repositories() {
        let dir = tempfile::tempdir().expect("tempdir");
        init_project(dir.path(), Duration::from_secs(20), &CancelFlag::new()).expect("init");
        let project = GitRepo::new(dir.path(), &AppConfig::default(), &RepoConfig::default()).expect("repo");
        let in_repo = InRepoStore::new(project.clone());
        let hidden = hidden_refs::open(&project, "").expect("hidden refs");
        let beside = |location: &str| {
            sidecar::open(&project, location, &dir.path().join("clone"), Services::system().expect("services"))
                .expect("sidecar")
        };
        let two = manifest(&[("api", "https://h/o/api", None), ("web", "https://h/o/web.git", None)]);
        let refused = |store: &dyn ModelStore, manifest: &Manifest| match check_store_place(store, manifest) {
            Ok(()) => None,
            Err(Error::StoreInCodebase { store, codebase }) => Some((store, codebase)),
            Err(other) => panic!("{other}"),
        };
        assert_eq!(refused(&in_repo, &two), None, "a repository without a URL is no codebase");

        project.git(&["remote", "add", "origin", "git@h:o/web"]).expect("origin");
        let web = |store: &str| Some((store.to_owned(), "web".to_owned()));
        assert_eq!(refused(&in_repo, &two), web("in-repo"));
        assert_eq!(refused(&hidden, &two), web("hidden-refs"));
        assert_eq!(refused(&beside("ssh://git@h/o/web"), &two), web("sidecar"));
        assert_eq!(refused(&beside("ssh://git@h/o/architecture"), &two), None);

        let elsewhere = manifest(&[("api", "https://h/o/api", None), ("ios", "https://h/o/ios", None)]);
        let folders = manifest(&[("api", "https://h/o/web", Some("api")), ("web", "https://h/o/web", Some("web"))]);
        for allowed in [&elsewhere, &folders, &manifest(&[("web", "https://h/o/web", None)]), &manifest(&[])] {
            assert_eq!(refused(&in_repo, allowed), None);
        }

        let cel = Cel { model: Model::new(), manifest: Some(two), guide: None, rules: Default::default() };
        let files = serialize_cel(&cel).expect("files");
        let branch = BranchName::new(&project.current_branch().expect("branch")).expect("name");
        for store in [&in_repo as &dyn ModelStore, &hidden] {
            let written = store.write(&WriteRequest {
                branch: &branch,
                files: &files,
                meta: None,
                expected: &Expected::Absent,
                merged_from: None,
                when_ms: 1,
            });
            assert!(matches!(written, Err(Error::StoreInCodebase { .. })), "{written:?}");
        }
        assert!(!dir.path().join(".cel").exists(), "a refused write leaves nothing");
    }
}
