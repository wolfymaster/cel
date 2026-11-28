//! Which store a project uses: the `--store` flag, else the project's committed `cel.toml`,
//! else the user's `stores.toml` keyed by project identity, else the project's own `.cel/`.
//!
//! ```toml
//! # <project>/cel.toml
//! [store]
//! spec = "local-dir:../models"
//!
//! # ~/.config/cel/stores.toml
//! [projects."github.com/owner/repo"]
//! spec = "sidecar:git@host:team/models.git"
//! clone = "/home/me/models-clone"
//! ```
//!
//! `clone` (sidecar only) is where the sidecar's local working copy lives, an absolute path, and
//! only the user's file may say it: a project's own file is whatever its authors (or a hostile
//! checkout) wrote, and must not choose where on the machine a repository is created. Without it
//! the working copy is a directory named after the project and the sidecar, under the user's data
//! directory.
//!
//! Both files are strict (unknown keys are errors), size-capped and never followed through a
//! symlink. A spec that carries a password is refused: configuration is not a place for secrets.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use toml_edit::{DocumentMut, Item, Table, TableLike, value};
use xxhash_rust::xxh3::xxh3_128;

use super::types::{BackendId, ProjectIdentity, StoreSpec, strip_userinfo};
use crate::error::Error;
use crate::fsutil::{read_capped, write_atomic};
use crate::repo::GitRepo;

const PROJECT_CONFIG_FILE: &str = "cel.toml";
const USER_CONFIG_DIR: &str = "cel";
const USER_CONFIG_FILE: &str = "stores.toml";
/// A config naming a few stores is a few hundred bytes.
const MAX_CONFIG_BYTES: u64 = 256 * 1024;
/// How many trailing path segments `display_location` keeps for a path under the home directory.
const SHOWN_SEGMENTS: usize = 2;
/// Under the data directory: where the working copies of the backends that keep one live when no
/// `clone` says otherwise.
const DATA_DIR_ROOT: &str = "cel";
const SIDECAR_DATA_DIR: &str = "sidecars";
const OBJECT_STORE_DATA_DIR: &str = "object-stores";
/// Under the home directory, the XDG default of the data directory.
const DEFAULT_DATA_HOME: [&str; 2] = [".local", "share"];

/// Where the chosen spec came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigOrigin {
    Flag,
    ProjectFile(PathBuf),
    UserFile(PathBuf),
    Default,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedStore {
    pub spec: StoreSpec,
    pub origin: ConfigOrigin,
    /// Where the store keeps its own working copy (absolute): the configured `clone`, or for a
    /// sidecar without one the derived directory (`load_store_choice` fills it in).
    pub working_copy: Option<PathBuf>,
}

/// The process environment the resolution reads, captured once at startup.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoreEnv {
    pub config_home: Option<PathBuf>,
    pub data_home: Option<PathBuf>,
    pub home: Option<PathBuf>,
    /// The login name (`USER`, else `USERNAME`), for what a lock says about who holds it.
    pub user: Option<String>,
}

impl StoreEnv {
    pub fn from_process() -> Self {
        Self::from_lookup(&|name| std::env::var_os(name))
    }

    /// Reads `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `HOME` and the login name; a relative value is ignored, as the XDG rules say.
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<OsString>) -> Self {
        let absolute = |name: &str| get(name).map(PathBuf::from).filter(|path| path.is_absolute());
        let user = ["USER", "USERNAME"]
            .into_iter()
            .find_map(|name| get(name).and_then(|value| value.into_string().ok()).filter(|value| !value.is_empty()));
        Self {
            config_home: absolute("XDG_CONFIG_HOME"),
            data_home: absolute("XDG_DATA_HOME"),
            home: absolute("HOME"),
            user,
        }
    }

    fn user_config_path(&self) -> Option<PathBuf> {
        let base = self.config_home.clone().or_else(|| self.home.as_ref().map(|home| home.join(".config")))?;
        Some(base.join(USER_CONFIG_DIR).join(USER_CONFIG_FILE))
    }
}

/// A config file's location and text, as the pure resolution needs them.
#[derive(Clone, Copy, Debug)]
pub struct ConfigText<'a> {
    pub path: &'a Path,
    pub text: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectFile {
    store: Option<SpecEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpecEntry {
    spec: String,
    #[serde(default)]
    clone: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UserFile {
    #[serde(default)]
    projects: BTreeMap<String, SpecEntry>,
}

fn config_error(file: &ConfigText<'_>, reason: impl ToString) -> Error {
    Error::StoreConfigFile { path: file.path.display().to_string(), reason: reason.to_string() }
}

/// What a TOML error says without the part of the file it quotes: its `Display` prints the
/// offending source line, which here can be a password or a URL with userinfo. Messages of the
/// `invalid type: <kind> <value>, expected ...` family quote the value too, so only the
/// expectation is kept.
fn toml_reason(text: &str, error: &toml::de::Error) -> String {
    let message = error.message();
    let message = match message.split_once(", expected ") {
        Some((_, expected)) if message.starts_with("invalid ") => format!("expected {expected}"),
        _ => message.to_owned(),
    };
    match error.span() {
        Some(span) => {
            let before = text.get(..span.start).unwrap_or("");
            let line = before.matches('\n').count() + 1;
            let column = before.rsplit('\n').next().map_or(0, |tail| tail.chars().count()) + 1;
            format!("line {line}, column {column}: {message}")
        }
        None => message,
    }
}

fn parse_toml<T: serde::de::DeserializeOwned>(file: &ConfigText<'_>) -> Result<T, Error> {
    toml::from_str(file.text).map_err(|e| config_error(file, toml_reason(file.text, &e)))
}

fn parse_spec(file: &ConfigText<'_>, spec: &str) -> Result<StoreSpec, Error> {
    spec.parse().map_err(|e: Error| config_error(file, e))
}

/// The `clone` of an entry as an absolute path. Only a sidecar has a working copy to place.
fn clone_path(file: &ConfigText<'_>, spec: &StoreSpec, clone: Option<&str>) -> Result<Option<PathBuf>, Error> {
    let Some(clone) = clone else {
        return Ok(None);
    };
    if spec.backend() != BackendId::SIDECAR.as_str() {
        return Err(config_error(file, "clone only applies to the sidecar backend"));
    }
    if clone.is_empty() || clone.chars().any(char::is_control) {
        return Err(config_error(file, "clone must be a path without control characters"));
    }
    let path = Path::new(clone);
    if !path.is_absolute() {
        return Err(config_error(file, "clone must be an absolute path"));
    }
    Ok(Some(path.to_path_buf()))
}

/// Whether `location` names a place inside the project: relative, with no `..` component.
fn is_project_relative(location: &str) -> bool {
    let path = Path::new(location);
    path.is_relative() && !path.components().any(|part| matches!(part, Component::ParentDir))
}

/// The choice the project's `cel.toml` makes, or `None` when it has no `[store]`: the file is
/// the adopter's and may configure other things, so a missing table falls through to the user's
/// file.
fn project_choice(file: &ConfigText<'_>) -> Result<Option<ResolvedStore>, Error> {
    let parsed: ProjectFile = parse_toml(file)?;
    let Some(entry) = parsed.store else {
        return Ok(None);
    };
    if entry.clone.is_some() {
        return Err(config_error(file, "clone may only be set in the user's stores.toml"));
    }
    let spec = parse_spec(file, &entry.spec)?;
    if spec.backend() == BackendId::LOCAL_DIR.as_str() && !is_project_relative(spec.location()) {
        return Err(config_error(
            file,
            "a local-dir location committed with the project must be relative and stay inside it: an absolute \
             path belongs in the user's stores.toml",
        ));
    }
    Ok(Some(ResolvedStore { spec, origin: ConfigOrigin::ProjectFile(file.path.to_path_buf()), working_copy: None }))
}

/// The choice the user's `stores.toml` makes for `identity`. Every entry is checked, not only
/// ours: a secret anywhere in the file is refused, and so are two keys naming one project.
fn user_choice(file: &ConfigText<'_>, identity: &ProjectIdentity) -> Result<Option<ResolvedStore>, Error> {
    let parsed: UserFile = parse_toml(file)?;
    let mut entries = BTreeMap::new();
    for (key, entry) in &parsed.projects {
        let project = ProjectIdentity::from_config_key(key)
            .map_err(|e| config_error(file, format!("project key {:?}: {e}", strip_userinfo(key))))?;
        let spec = parse_spec(file, &entry.spec)?;
        let working_copy = clone_path(file, &spec, entry.clone.as_deref())?;
        if entries.insert(project.clone(), (spec, working_copy)).is_some() {
            return Err(config_error(file, format!("two entries name the project {project}")));
        }
    }
    Ok(entries.remove(identity).map(|(spec, working_copy)| ResolvedStore {
        spec,
        origin: ConfigOrigin::UserFile(file.path.to_path_buf()),
        working_copy,
    }))
}

fn default_choice() -> Result<ResolvedStore, Error> {
    Ok(ResolvedStore { spec: StoreSpec::new("in-repo", "")?, origin: ConfigOrigin::Default, working_copy: None })
}

/// The pure core of the choice. The flag wins without any file being looked at.
pub fn resolve_store(
    flag: Option<&StoreSpec>,
    project: Option<ConfigText<'_>>,
    user: Option<ConfigText<'_>>,
    identity: &ProjectIdentity,
) -> Result<ResolvedStore, Error> {
    if let Some(spec) = flag {
        return Ok(ResolvedStore { spec: spec.clone(), origin: ConfigOrigin::Flag, working_copy: None });
    }
    if let Some(choice) = project.map(|file| project_choice(&file)).transpose()?.flatten() {
        return Ok(choice);
    }
    if let Some(choice) = user.map(|file| user_choice(&file, identity)).transpose()?.flatten() {
        return Ok(choice);
    }
    default_choice()
}

/// The directory under the data directory that holds `backend`'s working copies; `None` for a
/// backend that keeps none.
fn data_subdir(backend: &str) -> Option<&'static str> {
    working_copy_backend(backend).map(|(_, subdir)| subdir)
}

/// The backend with the id `backend` and its data subdirectory, when it keeps a working copy: the
/// one list of such backends.
fn working_copy_backend(backend: &str) -> Option<(BackendId, &'static str)> {
    [(BackendId::SIDECAR, SIDECAR_DATA_DIR), (BackendId::OBJECT_STORE, OBJECT_STORE_DATA_DIR)]
        .into_iter()
        .find(|(id, _)| id.as_str() == backend)
}

/// The working copy of a store that has no configured `clone`: one directory per project and
/// location, `<data home>/cel/<sidecars|object-stores>/<xxh3-128 of identity and location>`, where
/// the data home is `XDG_DATA_HOME` or `~/.local/share`. Deterministic, so every command finds the
/// same copy. Fails with `InvalidStoreSpec` when `backend` keeps no working copy or no data home
/// can be found.
pub fn working_copy_dir(
    env: &StoreEnv,
    backend: BackendId,
    identity: &ProjectIdentity,
    location: &str,
) -> Result<PathBuf, Error> {
    let invalid = |reason| Error::InvalidStoreSpec { input: format!("{backend}:{}", strip_userinfo(location)), reason };
    let subdir = data_subdir(backend.as_str()).ok_or_else(|| invalid("this backend keeps no working copy"))?;
    let base = env
        .data_home
        .clone()
        .or_else(|| {
            env.home.as_ref().map(|home| DEFAULT_DATA_HOME.iter().fold(home.clone(), |path, part| path.join(part)))
        })
        .ok_or_else(|| invalid("no working copy directory: set clone, XDG_DATA_HOME or HOME"))?;
    Ok(base.join(DATA_DIR_ROOT).join(subdir).join(working_copy_key(identity, location)))
}

/// Names one project's use of one store location: the xxh3-128 of identity and location, in hex. It
/// is the working copy's directory name and, for a sidecar, the marker inside it.
pub(super) fn working_copy_key(identity: &ProjectIdentity, location: &str) -> String {
    let key = format!("{identity}\0{location}");
    xxh3_128(key.as_bytes()).to_be_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

fn read_config(path: &Path) -> Result<Option<String>, Error> {
    read_capped(path, MAX_CONFIG_BYTES).map_err(|e| match e {
        Error::StoreLayout { path, reason } => Error::StoreConfigFile { path, reason },
        other => other,
    })
}

/// Reads the project's `cel.toml` and the user's `stores.toml` (each only when it exists and is
/// needed) and resolves the choice for `project`.
pub fn load_store_choice(flag: Option<&StoreSpec>, project: &GitRepo, env: &StoreEnv) -> Result<ResolvedStore, Error> {
    let identity = || ProjectIdentity::of_project(project.origin_url()?.as_deref(), project.toplevel());
    let mut resolved = if let Some(flag) = flag {
        ResolvedStore { spec: flag.clone(), origin: ConfigOrigin::Flag, working_copy: None }
    } else {
        let project_path = project.toplevel().join(PROJECT_CONFIG_FILE);
        let project_text = read_config(&project_path)?;
        let from_project = project_text
            .as_deref()
            .map(|text| project_choice(&ConfigText { path: &project_path, text }))
            .transpose()?
            .flatten();
        match from_project {
            Some(choice) => choice,
            None => {
                let user_path = env.user_config_path();
                let user_text = user_path.as_deref().map(read_config).transpose()?.flatten();
                resolve_store(
                    None,
                    None,
                    user_path.as_deref().zip(user_text.as_deref()).map(|(path, text)| ConfigText { path, text }),
                    &identity()?,
                )?
            }
        }
    };
    if let Some((backend, _)) = working_copy_backend(resolved.spec.backend())
        && resolved.working_copy.is_none()
    {
        resolved.working_copy = Some(working_copy_dir(env, backend, &identity()?, resolved.spec.location())?);
    }
    Ok(resolved)
}

/// Which of the two config files `set_store_choice` writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChoiceFile {
    /// The user's `stores.toml`, the entry keyed by the project's identity.
    User,
    /// The project's own `cel.toml`, committed with the code and shared by everyone.
    Project,
}

fn document_of(file: &ConfigText<'_>) -> Result<DocumentMut, Error> {
    file.text.parse().map_err(|e: toml_edit::TomlError| config_error(file, e.message()))
}

/// Sets `spec` in `entry` and leaves the comments around the old key and value where they were.
fn set_spec(entry: &mut dyn TableLike, spec: &StoreSpec) {
    let mut new = value(spec.written());
    match entry.get_mut("spec") {
        Some(old) => {
            if let (Some(old_value), Some(new_value)) = (old.as_value(), new.as_value_mut()) {
                *new_value.decor_mut() = old_value.decor().clone();
            }
            *old = new;
        }
        None => {
            entry.insert("spec", new);
        }
    }
}

fn spec_entry(spec: &StoreSpec, clone: Option<&str>) -> Table {
    let mut entry = Table::new();
    entry.insert("spec", value(spec.written()));
    if let Some(clone) = clone {
        entry.insert("clone", value(clone));
    }
    entry
}

/// `text` (the user's `stores.toml`, possibly empty) with the entry of `identity` set to `spec`.
/// Other projects' entries, comments and layout are kept as they are; an entry for the same project
/// under another spelling of its key is replaced by one under the normalised key. A `clone`
/// survives only when the spec does not change: it belongs to one sidecar. The file is checked
/// first, so a file that does not load is not rewritten.
pub(super) fn user_file_with(
    file: &ConfigText<'_>,
    identity: &ProjectIdentity,
    spec: &StoreSpec,
) -> Result<String, Error> {
    user_choice(file, identity)?;
    let mut document = document_of(file)?;
    if !document.contains_key("projects") {
        let mut projects = Table::new();
        projects.set_implicit(true);
        document.insert("projects", Item::Table(projects));
    }
    let projects = document
        .get_mut("projects")
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| config_error(file, "projects must be a table"))?;
    let same_project: Vec<String> = projects
        .iter()
        .map(|(key, _)| key.to_owned())
        .filter(|key| ProjectIdentity::from_config_key(key).is_ok_and(|found| found == *identity))
        .collect();
    let normalised = identity.to_string();
    if let [only] = same_project.as_slice()
        && *only == normalised
        && let Some(entry) = projects.get_mut(only).and_then(Item::as_table_like_mut)
    {
        let unchanged = entry.get("spec").and_then(Item::as_str).and_then(|text| text.parse::<StoreSpec>().ok());
        if unchanged.as_ref() != Some(spec) {
            entry.remove("clone");
        }
        set_spec(entry, spec);
        return Ok(document.to_string());
    }
    let mut kept_clone = None;
    for key in same_project {
        let Some(old) = projects.remove(&key) else {
            continue;
        };
        let Some(old) = old.as_table_like() else {
            continue;
        };
        let old_spec = old.get("spec").and_then(Item::as_str).and_then(|text| text.parse::<StoreSpec>().ok());
        if old_spec.as_ref() == Some(spec) {
            kept_clone = old.get("clone").and_then(Item::as_str).map(str::to_owned);
        }
    }
    projects.insert(&normalised, Item::Table(spec_entry(spec, kept_clone.as_deref())));
    Ok(document.to_string())
}

/// `text` (the project's `cel.toml`, possibly empty) with `[store]` set to `spec`, the rest of
/// the file untouched. Never writes a `clone`: a committed file must not choose where on a machine
/// a repository is made.
pub(super) fn project_file_with(file: &ConfigText<'_>, spec: &StoreSpec) -> Result<String, Error> {
    project_choice(file)?;
    let mut document = document_of(file)?;
    match document.get_mut("store").and_then(Item::as_table_like_mut) {
        Some(store) => set_spec(store, spec),
        None => {
            document.insert("store", Item::Table(spec_entry(spec, None)));
        }
    }
    Ok(document.to_string())
}

/// Records `spec` as the project's store in `file`, atomically, and returns the path written. Fails
/// without writing when the file as it is does not load, and with `StoreChoiceNotReadBack` when the
/// updated file would not give `spec` back for this project, so a choice is never silently ignored.
pub fn set_store_choice(
    file: ChoiceFile,
    spec: &StoreSpec,
    project: &GitRepo,
    env: &StoreEnv,
) -> Result<PathBuf, Error> {
    let path = match file {
        ChoiceFile::Project => project.toplevel().join(PROJECT_CONFIG_FILE),
        ChoiceFile::User => env.user_config_path().ok_or(Error::NoUserConfigDir)?,
    };
    let current = read_config(&path)?.unwrap_or_default();
    let text = ConfigText { path: &path, text: &current };
    let identity = ProjectIdentity::of_project(project.origin_url()?.as_deref(), project.toplevel())?;
    let updated = match file {
        ChoiceFile::Project => project_file_with(&text, spec)?,
        ChoiceFile::User => user_file_with(&text, &identity, spec)?,
    };
    let written = ConfigText { path: &path, text: &updated };
    let read_back = match file {
        ChoiceFile::Project => project_choice(&written)?,
        ChoiceFile::User => user_choice(&written, &identity)?,
    };
    if read_back.map(|choice| choice.spec).as_ref() != Some(spec) {
        return Err(Error::StoreChoiceNotReadBack { path: path.display().to_string(), spec: spec.to_string() });
    }
    write_atomic(&path, updated.as_bytes())?;
    Ok(path)
}

/// A store location made short and safe to show: a `file://` prefix, URL userinfo and query
/// removed, and a path that looks like it is in someone's home directory (under `home`, or under
/// `/home/<user>`, `/Users/<user>` or `/root`, whoever is asking) reduced to its last two segments.
/// The result is still untrusted text.
pub fn display_location(location: &str, home: Option<&Path>) -> String {
    let stripped = strip_userinfo(location);
    let shown = stripped.split(['?', '#']).next().unwrap_or("");
    let shown = shown.strip_prefix("file://").unwrap_or(shown);
    let path = Path::new(shown);
    if path.is_absolute() && (home.is_some_and(|home| path.starts_with(home)) || looks_like_home(path)) {
        let segments: Vec<_> = path
            .components()
            .filter_map(|c| match c {
                Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        return segments[segments.len().saturating_sub(SHOWN_SEGMENTS)..].join("/");
    }
    shown.to_owned()
}

/// Whether `path` is under a home directory by convention, so a badge made on another machine
/// (or with a different `HOME`) does not disclose the user name either.
fn looks_like_home(path: &Path) -> bool {
    let mut parts = path.components().filter_map(|c| match c {
        Component::Normal(name) => name.to_str(),
        _ => None,
    });
    matches!((parts.next(), parts.next()), (Some("home" | "Users"), Some(_)) | (Some("root"), _))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> ProjectIdentity {
        "github.com/o/r".parse().unwrap()
    }

    fn spec(text: &str) -> StoreSpec {
        text.parse().unwrap()
    }

    const PROJECT: &str = "[store]\nspec = \"local-dir:p\"\n";
    const USER: &str = "[projects.\"github.com/o/r\"]\nspec = \"local-dir:/u\"\n[projects.\"github.com/o/other\"]\nspec = \"in-repo\"\n";

    fn run(flag: Option<&str>, project: Option<&str>, user: Option<&str>) -> Result<ResolvedStore, Error> {
        let flag = flag.map(spec);
        let project_path = Path::new("/p/cel.toml");
        let user_path = Path::new("/h/stores.toml");
        resolve_store(
            flag.as_ref(),
            project.map(|text| ConfigText { path: project_path, text }),
            user.map(|text| ConfigText { path: user_path, text }),
            &identity(),
        )
    }

    #[test]
    fn test_resolve_store_precedence() {
        let table = [
            (Some("local-dir:/f"), Some(PROJECT), Some(USER), "local-dir:/f", ConfigOrigin::Flag),
            (None, Some(PROJECT), Some(USER), "local-dir:p", ConfigOrigin::ProjectFile("/p/cel.toml".into())),
            (None, None, Some(USER), "local-dir:/u", ConfigOrigin::UserFile("/h/stores.toml".into())),
            (None, None, None, "in-repo", ConfigOrigin::Default),
            (
                None,
                None,
                Some("[projects.\"github.com/o/nope\"]\nspec = \"in-repo\"\n"),
                "in-repo",
                ConfigOrigin::Default,
            ),
            (None, None, Some(""), "in-repo", ConfigOrigin::Default),
        ];
        for (flag, project, user, want, origin) in table {
            let got = run(flag, project, user).unwrap();
            assert_eq!((got.spec.to_string(), got.origin), (want.to_owned(), origin), "{flag:?} {project:?}");
        }
    }

    #[test]
    fn test_resolve_store_places_the_clone_from_the_user_file_only() {
        let user = "[projects.\"github.com/o/r\"]\nspec = \"sidecar:/r\"\nclone = \"/abs/clone\"\n";
        let got = run(None, None, Some(user)).unwrap();
        assert_eq!(got.working_copy, Some(PathBuf::from("/abs/clone")));
        let bare = "[projects.\"github.com/o/r\"]\nspec = \"sidecar:/r\"\n";
        assert_eq!(run(None, None, Some(bare)).unwrap().working_copy, None);
        for clone in ["../clone", "/abs", ""] {
            let project = format!("[store]\nspec = \"sidecar:/r\"\nclone = \"{clone}\"\n");
            match run(None, Some(&project), None) {
                Err(Error::StoreConfigFile { path, reason }) => {
                    assert_eq!(path, "/p/cel.toml", "{clone:?}");
                    assert!(reason.contains("stores.toml"), "{reason}");
                }
                other => panic!("{clone:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn test_working_copy_dir_is_deterministic_and_separates_projects_locations_and_backends() {
        let env = StoreEnv { data_home: Some("/data".into()), home: Some("/home/me".into()), ..StoreEnv::default() };
        let home_only = StoreEnv { home: Some("/home/me".into()), ..StoreEnv::default() };
        let (a, b): (ProjectIdentity, ProjectIdentity) =
            ("github.com/o/a".parse().unwrap(), "github.com/o/b".parse().unwrap());
        let sidecar = BackendId::SIDECAR;
        let dir = working_copy_dir(&env, sidecar, &a, "/srv/x.git").unwrap();
        assert_eq!(dir, working_copy_dir(&env, sidecar, &a, "/srv/x.git").unwrap());
        assert!(dir.starts_with("/data/cel/sidecars"), "{dir:?}");
        assert_ne!(dir, working_copy_dir(&env, sidecar, &b, "/srv/x.git").unwrap());
        assert_ne!(dir, working_copy_dir(&env, sidecar, &a, "/srv/y.git").unwrap());
        let home = working_copy_dir(&home_only, sidecar, &a, "/srv/x.git").unwrap();
        assert!(home.starts_with("/home/me/.local/share/cel/sidecars"), "{home:?}");
        let bucket = working_copy_dir(&env, BackendId::OBJECT_STORE, &a, "s3://b/p").unwrap();
        assert!(bucket.starts_with("/data/cel/object-stores"), "{bucket:?}");
        for (env, backend) in [(&StoreEnv::default(), sidecar), (&env, BackendId::LOCAL_DIR)] {
            let result = working_copy_dir(env, backend, &a, "/srv/x.git");
            assert!(matches!(result, Err(Error::InvalidStoreSpec { .. })), "{backend}: {result:?}");
        }
    }

    #[test]
    fn test_resolve_store_falls_through_a_project_file_without_a_store_table() {
        for project in ["", "# nothing here\n"] {
            let got = run(None, Some(project), Some(USER)).unwrap();
            assert_eq!(got.origin, ConfigOrigin::UserFile("/h/stores.toml".into()), "{project:?}");
            assert_eq!(run(None, Some(project), None).unwrap().origin, ConfigOrigin::Default);
        }
    }

    #[test]
    fn test_resolve_store_matches_user_keys_by_identity() {
        for key in
            ["GitHub.com/o/r.git", "https://github.com/o/r/", "git@github.com:o/r.git", "ssh://git@github.com:22/o/r"]
        {
            let user = format!("[projects.\"{key}\"]\nspec = \"local-dir:/u\"\n");
            assert_eq!(
                run(None, None, Some(&user)).unwrap().origin,
                ConfigOrigin::UserFile("/h/stores.toml".into()),
                "{key}"
            );
        }
        let twice = "[projects.\"github.com/o/r\"]\nspec = \"in-repo\"\n[projects.\"https://github.com/o/r.git\"]\nspec = \"in-repo\"\n";
        let unusable = "[projects.\"nonsense\"]\nspec = \"in-repo\"\n";
        for user in [twice, unusable] {
            assert!(matches!(run(None, None, Some(user)), Err(Error::StoreConfigFile { .. })), "{user}");
        }
    }

    #[test]
    fn test_resolve_store_errors_never_quote_the_file() {
        let table = [
            "[store]\nspec = \"in-repo\"\npassword = \"hunter2\"\n",
            "[store]\nspec = \"sidecar:https://me:hunter2@host/r\n",
            "[store]\nspec = \"sidecar:https://me:hunter2@host/r\"\nclone = 5\n",
            "store = \"hunter2\"\n",
            "[store]\nspec = [\"hunter2\"]\n",
            "hunter2\n",
        ];
        for project in table {
            let err = run(None, Some(project), None).unwrap_err();
            assert!(matches!(err, Error::StoreConfigFile { .. }), "{project:?}: {err}");
            assert!(!err.to_string().contains("hunter2"), "{project:?}: {err}");
        }
    }

    #[test]
    fn test_resolve_store_flag_ignores_broken_files() {
        assert!(run(Some("in-repo"), Some("not toml ["), Some("also [")).is_ok());
    }

    #[test]
    fn test_resolve_store_refuses_bad_config_naming_the_file() {
        let table = [
            ("syntax", Some("[store"), None, "/p/cel.toml"),
            ("unknown key", Some("[store]\nspec = \"in-repo\"\nextra = \"x\"\n"), None, "/p/cel.toml"),
            (
                "relative clone in the user file",
                None,
                Some("[projects.\"github.com/o/x\"]\nspec = \"sidecar:/r\"\nclone = \"rel\"\n"),
                "/h/stores.toml",
            ),
            ("unknown table", Some("[other]\n"), None, "/p/cel.toml"),
            ("missing spec", Some("[store]\n"), None, "/p/cel.toml"),
            ("secret", Some("[store]\nspec = \"sidecar:https://u:pw@h/r\"\n"), None, "/p/cel.toml"),
            ("bad spec", Some("[store]\nspec = \"\"\n"), None, "/p/cel.toml"),
            (
                "user unknown key",
                None,
                Some("[projects.\"github.com/o/x\"]\nspec = \"in-repo\"\nextra = 1\n"),
                "/h/stores.toml",
            ),
            (
                "user secret elsewhere",
                None,
                Some("[projects.\"github.com/o/x\"]\nspec = \"s:https://u:pw@h/r\"\n"),
                "/h/stores.toml",
            ),
        ];
        for (why, project, user, path) in table {
            match run(None, project, user) {
                Err(Error::StoreConfigFile { path: got, .. }) => assert_eq!(got, path, "{why}"),
                other => panic!("{why}: {other:?}"),
            }
        }
    }

    #[test]
    fn test_display_location_shortens_and_strips() {
        let home = Path::new("/home/me");
        let table = [
            ("/home/me/code/models", "code/models"),
            ("/home/me/models", "me/models"),
            ("file:///home/me/code/models", "code/models"),
            ("/home/other/code/models", "code/models"),
            ("/Users/other/code/models", "code/models"),
            ("/root/code/models", "code/models"),
            ("file:///srv/models", "/srv/models"),
            ("/srv/models/x", "/srv/models/x"),
            ("https://user@host/o/r?token=1", "https://host/o/r"),
            ("git@host:o/r.git", "git@host:o/r.git"),
            ("", ""),
        ];
        for (input, want) in table {
            assert_eq!(display_location(input, Some(home)), want, "{input}");
        }
        assert_eq!(display_location("/home/me/code/models", None), "code/models", "home-looking whatever HOME says");
        assert_eq!(display_location("/srv/code/models", None), "/srv/code/models");
    }

    #[test]
    fn test_store_env_ignores_relative_values() {
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            StoreEnv::from_lookup(&move |name| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| OsString::from(v)))
        };
        let env = lookup(&[("XDG_CONFIG_HOME", "rel"), ("XDG_DATA_HOME", "rel"), ("HOME", "/home/me")]);
        assert_eq!((env.config_home.clone(), env.data_home.clone()), (None, None));
        assert_eq!(env.user_config_path(), Some(PathBuf::from("/home/me/.config/cel/stores.toml")));
        let env = lookup(&[("XDG_CONFIG_HOME", "/cfg"), ("HOME", "/home/me")]);
        assert_eq!(env.user_config_path(), Some(PathBuf::from("/cfg/cel/stores.toml")));
        assert_eq!(lookup(&[]).user_config_path(), None);
    }

    #[test]
    fn test_store_env_takes_the_login_name_from_user_then_username() {
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            StoreEnv::from_lookup(&move |name| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| OsString::from(v)))
        };
        assert_eq!(lookup(&[("USER", "ada"), ("USERNAME", "other")]).user.as_deref(), Some("ada"));
        assert_eq!(lookup(&[("USER", ""), ("USERNAME", "grace")]).user.as_deref(), Some("grace"));
        assert_eq!(lookup(&[("USERNAME", "grace")]).user.as_deref(), Some("grace"));
        assert_eq!(lookup(&[]).user, None);
    }

    #[test]
    fn test_user_file_with_sets_one_entry_and_keeps_the_others() {
        let path = Path::new("/h/stores.toml");
        let existing = "[projects.\"https://GitHub.com/o/r.git\"]\nspec = \"sidecar:/r\"\nclone = \"/abs/c\"\n\
                        [projects.\"github.com/o/other\"]\nspec = \"in-repo\"\n";
        let table = [
            ("empty file", "", "local-dir:/u", "[projects.\"github.com/o/r\"]\nspec = \"local-dir:/u\"\n"),
            (
                "same project under another spelling, spec changed: key normalised, clone dropped",
                existing,
                "local-dir:/u",
                "[projects.\"github.com/o/other\"]\nspec = \"in-repo\"\n\n[projects.\"github.com/o/r\"]\nspec = \"local-dir:/u\"\n",
            ),
            (
                "same spec: clone kept",
                existing,
                "sidecar:/r",
                "[projects.\"github.com/o/other\"]\nspec = \"in-repo\"\n\n[projects.\"github.com/o/r\"]\nspec = \"sidecar:/r\"\nclone = \"/abs/c\"\n",
            ),
            (
                "ssh user name is kept",
                "",
                "sidecar:ssh://git@h/o/r.git",
                "[projects.\"github.com/o/r\"]\nspec = \"sidecar:ssh://git@h/o/r.git\"\n",
            ),
        ];
        for (name, text, new, want) in table {
            let got = user_file_with(&ConfigText { path, text }, &identity(), &spec(new)).unwrap();
            assert_eq!(got, want, "{name}");
            assert_eq!(run(None, None, Some(&got)).unwrap().spec, spec(new), "{name}: loads back");
        }
        for broken in ["[projects.\"github.com/o/r\"]\nspec = \"in-repo\"\nbogus = 1\n", "projects = 3\n"] {
            let result = user_file_with(&ConfigText { path, text: broken }, &identity(), &spec("in-repo"));
            assert!(matches!(result, Err(Error::StoreConfigFile { .. })), "{broken:?}: {result:?}");
        }
    }

    #[test]
    fn test_user_file_with_a_path_identity_loads_back() {
        let path = Path::new("/h/stores.toml");
        let project = ProjectIdentity::from_path(Path::new("/home/me/code/app")).unwrap();
        let got = user_file_with(&ConfigText { path, text: "" }, &project, &spec("local-dir:/u")).unwrap();
        assert!(got.contains(&format!("[projects.\"{project}\"]")), "{got}");
        let choice = user_choice(&ConfigText { path, text: &got }, &project).unwrap().expect("entry read back");
        assert_eq!(choice.spec, spec("local-dir:/u"));
    }

    #[test]
    fn test_config_rewrites_keep_comments_and_other_entries_as_written() {
        let path = Path::new("/h/stores.toml");
        let user = "# my stores\n[projects.\"github.com/o/other\"] # not this one\nspec = \"in-repo\"\n\n\
                    # this project\n[projects.\"github.com/o/r\"]\n# which store\nspec = \"local-dir:/u\" # here\n";
        let got = user_file_with(&ConfigText { path, text: user }, &identity(), &spec("local-dir:/v")).unwrap();
        assert_eq!(got, user.replace("local-dir:/u", "local-dir:/v"));

        let path = Path::new("/p/cel.toml");
        let project = "# the project\n\n# where models live\n[store]\nspec = \"in-repo\" # default\n";
        let got = project_file_with(&ConfigText { path, text: project }, &spec("sidecar:/r")).unwrap();
        assert_eq!(got, project.replace("\"in-repo\"", "\"sidecar:/r\""));
        let added = project_file_with(&ConfigText { path, text: "# keep\n" }, &spec("in-repo")).unwrap();
        assert!(added.contains("# keep\n") && added.contains("[store]\nspec = \"in-repo\"\n"), "{added}");
    }

    #[test]
    fn test_a_committed_local_dir_location_must_stay_inside_the_project() {
        let table = [
            ("local-dir:models", true),
            ("local-dir:a/b", true),
            ("local-dir:/abs", false),
            ("local-dir:../up", false),
            ("local-dir:a/../../up", false),
            ("sidecar:/abs/elsewhere", true),
        ];
        for (spec_text, ok) in table {
            let project = format!("[store]\nspec = \"{spec_text}\"\n");
            let got = run(None, Some(&project), None);
            match (ok, got) {
                (true, Ok(_)) => {}
                (false, Err(Error::StoreConfigFile { path, reason })) => {
                    assert_eq!(path, "/p/cel.toml", "{spec_text}");
                    assert!(reason.contains("stores.toml"), "{reason}");
                }
                (_, other) => panic!("{spec_text}: {other:?}"),
            }
        }
        // The user's own file may name any directory.
        let user = "[projects.\"github.com/o/r\"]\nspec = \"local-dir:/abs\"\n";
        assert_eq!(run(None, None, Some(user)).unwrap().spec, spec("local-dir:/abs"));
    }

    #[test]
    fn test_choosing_a_user_store_without_a_config_directory_says_so() {
        let (_dir, project) = crate::store::testutil::scratch_repo();
        let result = set_store_choice(ChoiceFile::User, &spec("in-repo"), &project, &StoreEnv::default());
        assert!(matches!(result, Err(Error::NoUserConfigDir)), "{result:?}");
    }

    #[test]
    fn test_project_file_with_sets_the_store_table_and_never_a_clone() {
        let path = Path::new("/p/cel.toml");
        let got = project_file_with(&ConfigText { path, text: "" }, &spec("sidecar:/r")).unwrap();
        assert_eq!(got, "[store]\nspec = \"sidecar:/r\"\n");
        let replaced = project_file_with(&ConfigText { path, text: &got }, &spec("in-repo")).unwrap();
        assert_eq!(replaced, "[store]\nspec = \"in-repo\"\n");
        let with_clone = "[store]\nspec = \"sidecar:/r\"\nclone = \"/x\"\n";
        let refused = project_file_with(&ConfigText { path, text: with_clone }, &spec("in-repo"));
        assert!(matches!(refused, Err(Error::StoreConfigFile { .. })), "{refused:?}");
    }
}
