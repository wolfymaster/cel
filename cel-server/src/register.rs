//! Registering projects over MCP, for a server that hosts the projects of a registry file.
//!
//! A caller names a project, where its code lives and where its model is kept. The server clones
//! the code under its data directory and writes the project into the registry; the registry
//! follower then starts it. What the caller sends never becomes a path: the clone and the model
//! directory are derived from the validated name.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cel_app::{
    BackendId, CancelFlag, ProjectEntry, ProjectRegistry, RegistryConflict, SshKeys, Started, StoreSpec, clone_project,
    init_project, is_access_failure, is_ssh, start_model, validate_repo_url,
};
use cel_core::{Codebase, validate_codebases, validate_plan_name};
use serde::Deserialize;
use tokio::sync::Mutex;

use crate::ssh_keys_page::SSH_KEYS_ROUTE;

const REPOS_DIR: &str = "repos";
const CODEBASES_DIR: &str = "codebases";
const MODELS_DIR: &str = "models";
const SSH_KEYS_DIR: &str = "ssh-keys";

/// A registration as the caller sends it.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegisterRequest {
    pub name: String,
    /// Where the project's code is cloned from. Absent for a project that has no remote.
    #[serde(default)]
    pub repo: Option<String>,
    /// A store spec: `in-repo`, `hidden-refs`, `sidecar:<url>`, `object-store:s3://...` or
    /// `local-dir`. Absent means `in-repo` for a project with a repo and `local-dir` without.
    #[serde(default)]
    pub store: Option<String>,
    /// The repositories of a project made of several, instead of `repo`.
    #[serde(default)]
    pub codebases: Vec<Codebase>,
}

/// Where a server with `data_dir` keeps the clones it makes.
pub(crate) fn clones_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(REPOS_DIR)
}

/// Where a server with `data_dir` clones what its projects list as codebases, in a directory per
/// project.
pub(crate) fn codebases_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(CODEBASES_DIR)
}

/// Where a server with `data_dir` keeps the private keys it was given.
pub(crate) fn ssh_keys_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(SSH_KEYS_DIR)
}

/// Why a registration or removal was refused. `code` is the stable word callers match on.
#[derive(Debug)]
pub(crate) struct Refusal {
    pub code: &'static str,
    pub message: String,
}

impl Refusal {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}

/// What a registration decided before touching the disk.
#[derive(Debug, PartialEq, Eq)]
struct Plan {
    entry: ProjectEntry,
    /// The remote to clone the code from; `None` makes an empty repository.
    clone_from: Option<String>,
    /// The codebases the first model lists, and the store it goes in; `None` when the project brings
    /// its model or starts without one.
    first_model: Option<(StoreSpec, Vec<Codebase>)>,
}

/// Turns a request into the registry entry it stands for, or says why not. Pure: nothing is
/// created.
fn plan(request: &RegisterRequest, data_dir: &Path) -> Result<Plan, Refusal> {
    validate_plan_name(&request.name).map_err(|e| Refusal::new("invalid_name", e.to_string()))?;
    if let Some(repo) = &request.repo {
        validate_repo_url(repo).map_err(|reason| Refusal::new("invalid_repo", reason))?;
    }
    if !request.codebases.is_empty() && request.repo.is_some() {
        return Err(Refusal::new(
            "invalid_repo",
            "give either repo or codebases: with codebases, list every repository there",
        ));
    }
    validate_codebases(&request.codebases).map_err(|e| Refusal::new("invalid_codebase", e.to_string()))?;
    let default_store = if request.repo.is_some() { BackendId::IN_REPO } else { BackendId::LOCAL_DIR };
    let written = request.store.as_deref().unwrap_or(default_store.as_str());
    let spec: StoreSpec = written.parse().map_err(|e: cel_app::Error| Refusal::new("invalid_store", e.to_string()))?;
    let backend = spec.backend();
    let location_given = !spec.location().is_empty();
    let store = if backend == BackendId::LOCAL_DIR.as_str() {
        if location_given {
            return Err(Refusal::new(
                "invalid_store",
                "local-dir takes no location: the server keeps the model under its own data directory",
            ));
        }
        let dir = data_dir.join(MODELS_DIR).join(&request.name);
        Some(format!("{}:{}", BackendId::LOCAL_DIR, dir.display()))
    } else if backend == BackendId::IN_REPO.as_str() {
        if location_given {
            return Err(Refusal::new("invalid_store", "in-repo takes no location"));
        }
        if request.repo.is_none() {
            return Err(Refusal::new("invalid_store", "in-repo keeps the model in the repository: give a repo"));
        }
        None
    } else if backend == BackendId::HIDDEN_REFS.as_str() && request.repo.is_none() {
        return Err(Refusal::new("invalid_store", "hidden-refs keeps the model in the repository: give a repo"));
    } else {
        Some(spec.written())
    };
    let first_model = match (&store, request.codebases.is_empty()) {
        (_, true) => None,
        (Some(written), false) if backend == BackendId::LOCAL_DIR.as_str() => {
            let spec = written.parse().map_err(|e: cel_app::Error| Refusal::new("invalid_store", e.to_string()))?;
            Some((spec, request.codebases.clone()))
        }
        _ => {
            return Err(Refusal::new(
                "invalid_store",
                "codebases needs the local-dir store: for another one, put a cel.json that lists the codebases there \
                 and register the project without codebases",
            ));
        }
    };
    let path = clones_dir(data_dir).join(&request.name);
    Ok(Plan {
        entry: ProjectEntry { name: request.name.clone(), path, repo: request.repo.clone(), store, push: None },
        clone_from: request.repo.clone(),
        first_model,
    })
}

/// Writes registrations into the registry file the server follows.
pub(crate) struct Registrar {
    file: PathBuf,
    /// Where clones and models go; `None` leaves registering switched off.
    data_dir: Option<PathBuf>,
    ssh_keys: Option<Arc<SshKeys>>,
    git_timeout: Duration,
    /// Serialises read-modify-write of the registry file and the clone that goes with it.
    write: Mutex<()>,
}

impl Registrar {
    pub(crate) fn new(
        file: PathBuf,
        data_dir: Option<PathBuf>,
        ssh_keys: Option<Arc<SshKeys>>,
        git_timeout: Duration,
    ) -> Arc<Self> {
        Arc::new(Self { file, data_dir, ssh_keys, git_timeout, write: Mutex::new(()) })
    }

    fn data_dir(&self) -> Result<&Path, Refusal> {
        self.data_dir.as_deref().ok_or_else(|| {
            Refusal::new(
                "registration_disabled",
                "this server was started without --data-dir, so it cannot register projects",
            )
        })
    }

    /// Clones or creates the project and adds it to the registry. Registering what is already
    /// registered, with the same repo and store, succeeds and changes nothing.
    pub(crate) async fn register(&self, request: RegisterRequest) -> Result<ProjectEntry, Refusal> {
        let data_dir = self.data_dir()?;
        let Plan { entry, clone_from, first_model } = plan(&request, data_dir)?;
        let _writing = self.write.lock().await;
        let mut registry = self.load().await?;
        // Checked before cloning, so a refused registration leaves nothing behind.
        registry.add(entry.clone()).map_err(|conflict| conflict_refusal(&conflict))?;
        self.prepare_checkout(&entry.path, clone_from.as_deref()).await?;
        if let Some((spec, codebases)) = first_model {
            let (path, name) = (entry.path.clone(), entry.name.clone());
            let started = tokio::task::spawn_blocking(move || start_model(&path, &spec, &name, &codebases))
                .await
                .map_err(|e| Refusal::new("internal", format!("model task failed: {e}")))?
                .map_err(|e| Refusal::new("model_unwritable", e.to_string()))?;
            if started == Started::ListsOthers {
                return Err(Refusal::new(
                    "settings_differ",
                    format!("the server already keeps a model of {} that lists other codebases", entry.name),
                ));
            }
        }
        self.save(registry).await?;
        Ok(entry)
    }

    /// Takes the project out of the registry. Its clone and model stay on disk, so registering the
    /// name again picks them up.
    pub(crate) async fn unregister(&self, name: &str) -> Result<bool, Refusal> {
        self.data_dir()?;
        let _writing = self.write.lock().await;
        let mut registry = self.load().await?;
        let removed = registry.remove(name);
        if removed {
            self.save(registry).await?;
        }
        Ok(removed)
    }

    async fn load(&self) -> Result<ProjectRegistry, Refusal> {
        let file = self.file.clone();
        tokio::task::spawn_blocking(move || ProjectRegistry::load(&file))
            .await
            .map_err(|e| Refusal::new("internal", format!("registry task failed: {e}")))?
            .map_err(|e| Refusal::new("registry_unreadable", e.to_string()))
    }

    async fn save(&self, registry: ProjectRegistry) -> Result<(), Refusal> {
        let file = self.file.clone();
        tokio::task::spawn_blocking(move || registry.save(&file))
            .await
            .map_err(|e| Refusal::new("internal", format!("registry task failed: {e}")))?
            .map_err(|e| Refusal::new("registry_unwritable", e.to_string()))
    }

    /// Makes `path` a git work tree: cloned from `remote`, else a fresh repository with one empty
    /// commit. A path that already is one is left alone, which is what makes registering again
    /// after an unregister cheap and safe.
    async fn prepare_checkout(&self, path: &Path, remote: Option<&str>) -> Result<(), Refusal> {
        if path.join(".git").exists() {
            return Ok(());
        }
        let parent = path.parent().ok_or_else(|| Refusal::new("internal", "the project path has no parent"))?;
        tokio::fs::create_dir_all(parent).await.map_err(|e| Refusal::new("data_dir_unwritable", e.to_string()))?;
        let partial = path.with_extension("partial");
        remove_dir_if_present(&partial).await?;
        match remote {
            Some(url) => {
                let (parent, into, from) = (parent.to_path_buf(), partial.clone(), url.to_owned());
                let keys = self.ssh_keys.clone();
                self.git(Some(url), move |timeout, cancel| {
                    clone_project(&parent, &into.to_string_lossy(), &from, keys.as_deref(), timeout, cancel)
                })
                .await?;
            }
            None => {
                tokio::fs::create_dir_all(&partial)
                    .await
                    .map_err(|e| Refusal::new("data_dir_unwritable", e.to_string()))?;
                let dir = partial.clone();
                self.git(None, move |timeout, cancel| init_project(&dir, timeout, cancel)).await?;
            }
        }
        tokio::fs::rename(&partial, path).await.map_err(|e| Refusal::new("data_dir_unwritable", e.to_string()))
    }

    /// Runs `work`, which runs git, off the async threads. Git is stopped when the caller goes away.
    async fn git<F>(&self, url: Option<&str>, work: F) -> Result<(), Refusal>
    where
        F: FnOnce(Duration, &CancelFlag) -> Result<(), cel_app::Error> + Send + 'static,
    {
        let timeout = self.git_timeout;
        let stop = CancelOnDrop(CancelFlag::default());
        let cancel = stop.0.clone();
        let done = tokio::task::spawn_blocking(move || work(timeout, &cancel))
            .await
            .map_err(|e| Refusal::new("internal", format!("git task failed: {e}")))?;
        done.map_err(|error| match error {
            cel_app::Error::GitFailed { stderr, .. } => {
                let mut message = url.map_or_else(|| stderr.clone(), |url| stderr.replace(url, "<repo>"));
                if url.is_some_and(is_ssh) && is_access_failure(&stderr) {
                    message.push_str(&format!(
                        "\nIt may need a private key: a person can add one on this server's page {SSH_KEYS_ROUTE}, then register again."
                    ));
                }
                Refusal::new("git_failed", message)
            }
            cel_app::Error::GitTimeout { .. } => {
                Refusal::new("git_timeout", format!("git took longer than {timeout:?}"))
            }
            other => Refusal::new("git_unavailable", other.to_string()),
        })
    }
}

/// Stops the git run of a request that was dropped, which would otherwise go on until its deadline.
struct CancelOnDrop(CancelFlag);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn remove_dir_if_present(path: &Path) -> Result<(), Refusal> {
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Refusal::new("data_dir_unwritable", e.to_string())),
    }
}

fn conflict_refusal(conflict: &RegistryConflict) -> Refusal {
    match conflict {
        RegistryConflict::NameTaken { name, path } => {
            Refusal::new("name_taken", format!("project {name} is already registered at {}", path.display()))
        }
        RegistryConflict::PathRegistered { name } => {
            Refusal::new("path_registered", format!("that checkout already belongs to project {name}"))
        }
        RegistryConflict::SettingsDiffer { name } => Refusal::new(
            "settings_differ",
            format!("project {name} is registered with another repo or store: unregister it first"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn request(name: &str, repo: Option<&str>, store: Option<&str>) -> RegisterRequest {
        RegisterRequest {
            name: name.into(),
            repo: repo.map(Into::into),
            store: store.map(Into::into),
            codebases: Vec::new(),
        }
    }

    fn data() -> PathBuf {
        PathBuf::from("/data")
    }

    #[test]
    fn test_plan_derives_paths_from_the_name_alone() {
        let plan = plan(&request("api", Some("https://github.com/acme/api"), None), &data()).expect("plan");
        assert_eq!(plan.entry.path, PathBuf::from("/data/repos/api"));
        assert_eq!(plan.entry.store, None, "in-repo is the project's own default");
        assert_eq!(plan.clone_from.as_deref(), Some("https://github.com/acme/api"));

        let plan = super::plan(&request("notes", None, None), &data()).expect("plan");
        assert_eq!(plan.entry.store.as_deref(), Some("local-dir:/data/models/notes"));
        assert_eq!(plan.clone_from, None);
    }

    #[test]
    fn test_plan_refuses_what_a_registration_must_not_do() {
        let cases = [
            (request("../x", None, None), "invalid_name"),
            (request("api", Some("/etc"), None), "invalid_repo"),
            (request("api", Some("file:///etc"), None), "invalid_repo"),
            (request("api", None, Some("local-dir:/etc")), "invalid_store"),
            (request("api", None, Some("in-repo")), "invalid_store"),
            (request("api", None, Some("hidden-refs")), "invalid_store"),
            (request("api", Some("https://h/x"), Some("in-repo:/x")), "invalid_store"),
            (request("api", Some("https://h/x"), Some("Not A Store")), "invalid_store"),
        ];
        for (request, code) in cases {
            let refusal = plan(&request, &data()).expect_err(code);
            assert_eq!(refusal.code, code, "{request:?}");
        }
    }

    fn with_codebases(names: &[&str], repo: Option<&str>, store: Option<&str>) -> RegisterRequest {
        let codebases = names.iter().map(|name| json!({"name": name, "repo": format!("https://h/{name}")}));
        let codebases = serde_json::from_value(codebases.collect()).expect("codebases");
        RegisterRequest { codebases, ..request("shop", repo, store) }
    }

    #[test]
    fn test_plan_refuses_codebases_it_cannot_list() {
        for (request, code) in [
            (with_codebases(&["api"], Some("https://h/x"), None), "invalid_repo"),
            (with_codebases(&["api", "api"], None, None), "invalid_codebase"),
            (with_codebases(&["Not Valid"], None, None), "invalid_codebase"),
            (with_codebases(&["api"], None, Some("object-store:s3://bucket/shop")), "invalid_store"),
        ] {
            assert_eq!(plan(&request, &data()).expect_err(code).code, code, "{request:?}");
        }
    }

    #[tokio::test]
    async fn test_register_starts_a_model_that_lists_the_codebases_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registrar = registrar(dir.path(), true);
        let asked = with_codebases(&["api", "web"], None, None);
        let first = registrar.register(asked.clone()).await.expect("register");
        assert_eq!(registrar.register(asked.clone()).await.expect("again"), first);
        // The model outlives the registration, so it is what a later one is compared with.
        registrar.unregister("shop").await.expect("unregister");
        let other = registrar.register(with_codebases(&["api"], None, None)).await.expect_err("others");
        assert_eq!(other.code, "settings_differ");
        assert!(ProjectRegistry::load(&dir.path().join("projects.toml")).expect("load").entries().is_empty());
        registrar.register(asked).await.expect("the same codebases pick the model up again");
    }

    #[test]
    fn test_plan_keeps_remote_stores_as_the_caller_wrote_them() {
        let plan =
            plan(&request("api", Some("https://h/x"), Some("object-store:s3://bucket/api")), &data()).expect("plan");
        assert_eq!(plan.entry.store.as_deref(), Some("object-store:s3://bucket/api"));
    }

    fn registrar(dir: &Path, enabled: bool) -> Arc<Registrar> {
        Registrar::new(dir.join("projects.toml"), enabled.then(|| dir.join("data")), None, Duration::from_secs(30))
    }

    #[tokio::test]
    async fn test_register_without_a_data_dir_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let refusal = registrar(dir.path(), false).register(request("api", None, None)).await.expect_err("disabled");
        assert_eq!(refusal.code, "registration_disabled");
    }

    #[tokio::test]
    async fn test_register_creates_a_checkout_and_is_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registrar = registrar(dir.path(), true);
        let first = registrar.register(request("notes", None, None)).await.expect("register");
        assert!(first.path.join(".git").exists());
        let again = registrar.register(request("notes", None, None)).await.expect("register again");
        assert_eq!(first, again);
        let registry = ProjectRegistry::load(&dir.path().join("projects.toml")).expect("load");
        assert_eq!(registry.entries().len(), 1);

        let clash = registrar.register(request("notes", None, Some("sidecar:https://h/x"))).await.expect_err("clash");
        assert_eq!(clash.code, "settings_differ");
    }

    #[tokio::test]
    async fn test_register_clones_a_local_remote_only_through_allowed_protocols() {
        let dir = tempfile::tempdir().expect("tempdir");
        // The URL passes the shape check, but nothing listens there: the failure must be git's, and
        // must not leave a half-made checkout or a registry entry.
        let registrar = Registrar::new(
            dir.path().join("projects.toml"),
            Some(dir.path().join("data")),
            None,
            Duration::from_secs(20),
        );
        let refusal = registrar
            .register(request("ghost", Some("https://127.0.0.1:9/x.git"), None))
            .await
            .expect_err("unreachable");
        assert!(matches!(refusal.code, "git_failed" | "git_timeout"), "{refusal:?}");
        assert!(!dir.path().join("data/repos/ghost").exists());
        assert!(!dir.path().join("data/repos/ghost.partial").exists());
        assert!(ProjectRegistry::load(&dir.path().join("projects.toml")).expect("load").entries().is_empty());
    }

    #[tokio::test]
    async fn test_unregister_keeps_the_checkout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registrar = registrar(dir.path(), true);
        let entry = registrar.register(request("notes", None, None)).await.expect("register");
        assert!(registrar.unregister("notes").await.expect("unregister"));
        assert!(!registrar.unregister("notes").await.expect("again"));
        assert!(entry.path.join(".git").exists());
    }
}
