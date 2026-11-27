//! Which store a project uses: the `--store` flag, else the project's committed `canvas.toml`,
//! else the user's `stores.toml` keyed by project identity, else the project's own `.canvas/`.
//!
//! ```toml
//! # <project>/canvas.toml
//! [store]
//! spec = "local-dir:../models"
//!
//! # ~/.config/canvas/stores.toml
//! [projects."github.com/owner/repo"]
//! spec = "local-dir:/srv/models/repo"
//! ```
//!
//! Both files are strict (unknown keys are errors), size-capped and never followed through a
//! symlink. A spec that carries a password is refused: configuration is not a place for secrets.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use super::types::{ProjectIdentity, StoreSpec, strip_userinfo};
use crate::error::Error;
use crate::fsutil::read_capped;
use crate::repo::GitRepo;

const PROJECT_CONFIG_FILE: &str = "canvas.toml";
const USER_CONFIG_DIR: &str = "canvas";
const USER_CONFIG_FILE: &str = "stores.toml";
/// A config naming a few stores is a few hundred bytes.
const MAX_CONFIG_BYTES: u64 = 256 * 1024;
/// How many trailing path segments `display_location` keeps for a path under the home directory.
const SHOWN_SEGMENTS: usize = 2;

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
}

/// The process environment the resolution reads, captured once at startup.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoreEnv {
    pub config_home: Option<PathBuf>,
    pub home: Option<PathBuf>,
}

impl StoreEnv {
    pub fn from_process() -> Self {
        Self::from_lookup(&|name| std::env::var_os(name))
    }

    /// Reads `XDG_CONFIG_HOME` and `HOME`; a relative value is ignored, as the XDG rules say.
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<OsString>) -> Self {
        let absolute = |name: &str| get(name).map(PathBuf::from).filter(|path| path.is_absolute());
        Self { config_home: absolute("XDG_CONFIG_HOME"), home: absolute("HOME") }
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
    store: SpecEntry,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpecEntry {
    spec: String,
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

fn parse_spec(file: &ConfigText<'_>, spec: &str) -> Result<StoreSpec, Error> {
    spec.parse().map_err(|e: Error| config_error(file, e))
}

/// The pure core of the choice. The flag wins without any file being looked at.
pub fn resolve_store(
    flag: Option<&StoreSpec>,
    project: Option<ConfigText<'_>>,
    user: Option<ConfigText<'_>>,
    identity: &ProjectIdentity,
) -> Result<ResolvedStore, Error> {
    if let Some(spec) = flag {
        return Ok(ResolvedStore { spec: spec.clone(), origin: ConfigOrigin::Flag });
    }
    if let Some(file) = project {
        let parsed: ProjectFile = toml::from_str(file.text).map_err(|e| config_error(&file, e))?;
        let spec = parse_spec(&file, &parsed.store.spec)?;
        return Ok(ResolvedStore { spec, origin: ConfigOrigin::ProjectFile(file.path.to_path_buf()) });
    }
    if let Some(file) = user {
        let parsed: UserFile = toml::from_str(file.text).map_err(|e| config_error(&file, e))?;
        // Every entry is checked, not only ours: a secret anywhere in the file is refused.
        let mut specs = BTreeMap::new();
        for (key, entry) in &parsed.projects {
            specs.insert(key.as_str(), parse_spec(&file, &entry.spec)?);
        }
        if let Some(spec) = specs.remove(identity.as_str()) {
            return Ok(ResolvedStore { spec, origin: ConfigOrigin::UserFile(file.path.to_path_buf()) });
        }
    }
    Ok(ResolvedStore { spec: StoreSpec::new("in-repo", "")?, origin: ConfigOrigin::Default })
}

fn read_config(path: &Path) -> Result<Option<String>, Error> {
    read_capped(path, MAX_CONFIG_BYTES).map_err(|e| match e {
        Error::StoreLayout { path, reason } => Error::StoreConfigFile { path, reason },
        other => other,
    })
}

/// Reads the project's `canvas.toml` and the user's `stores.toml` (each only when it exists and is
/// needed) and resolves the choice for `project`.
pub fn load_store_choice(flag: Option<&StoreSpec>, project: &GitRepo, env: &StoreEnv) -> Result<ResolvedStore, Error> {
    if flag.is_some() {
        return resolve_store(flag, None, None, &ProjectIdentity::of_project(None, project.toplevel())?);
    }
    let identity = ProjectIdentity::of_project(project.origin_url()?.as_deref(), project.toplevel())?;
    let project_path = project.toplevel().join(PROJECT_CONFIG_FILE);
    let project_text = read_config(&project_path)?;
    let user_path = env.user_config_path();
    let user_text = match (&project_text, &user_path) {
        (None, Some(path)) => read_config(path)?,
        _ => None,
    };
    resolve_store(
        flag,
        project_text.as_deref().map(|text| ConfigText { path: &project_path, text }),
        user_path.as_deref().zip(user_text.as_deref()).map(|(path, text)| ConfigText { path, text }),
        &identity,
    )
}

/// A store location made short and safe to show: URL userinfo and query removed, and a path under
/// `home` reduced to its last two segments. The result is still untrusted text.
pub fn display_location(location: &str, home: Option<&Path>) -> String {
    let stripped = strip_userinfo(location);
    let shown = stripped.split(['?', '#']).next().unwrap_or("");
    let path = Path::new(shown);
    if path.is_absolute() && home.is_some_and(|home| path.starts_with(home)) {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> ProjectIdentity {
        "github.com/o/r".parse().unwrap()
    }

    fn spec(text: &str) -> StoreSpec {
        text.parse().unwrap()
    }

    const PROJECT: &str = "[store]\nspec = \"local-dir:/p\"\n";
    const USER: &str =
        "[projects.\"github.com/o/r\"]\nspec = \"local-dir:/u\"\n[projects.\"other\"]\nspec = \"in-repo\"\n";

    fn run(flag: Option<&str>, project: Option<&str>, user: Option<&str>) -> Result<ResolvedStore, Error> {
        let flag = flag.map(spec);
        let project_path = Path::new("/p/canvas.toml");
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
            (None, Some(PROJECT), Some(USER), "local-dir:/p", ConfigOrigin::ProjectFile("/p/canvas.toml".into())),
            (None, None, Some(USER), "local-dir:/u", ConfigOrigin::UserFile("/h/stores.toml".into())),
            (None, None, None, "in-repo", ConfigOrigin::Default),
            (None, None, Some("[projects.\"nope\"]\nspec = \"in-repo\"\n"), "in-repo", ConfigOrigin::Default),
            (None, None, Some(""), "in-repo", ConfigOrigin::Default),
        ];
        for (flag, project, user, want, origin) in table {
            let got = run(flag, project, user).unwrap();
            assert_eq!((got.spec.to_string(), got.origin), (want.to_owned(), origin), "{flag:?} {project:?}");
        }
    }

    #[test]
    fn test_resolve_store_flag_ignores_broken_files() {
        assert!(run(Some("in-repo"), Some("not toml ["), Some("also [")).is_ok());
    }

    #[test]
    fn test_resolve_store_refuses_bad_config_naming_the_file() {
        let table = [
            ("syntax", Some("[store"), None, "/p/canvas.toml"),
            ("unknown key", Some("[store]\nspec = \"in-repo\"\nclone = \"x\"\n"), None, "/p/canvas.toml"),
            ("unknown table", Some("[other]\n"), None, "/p/canvas.toml"),
            ("missing spec", Some("[store]\n"), None, "/p/canvas.toml"),
            ("secret", Some("[store]\nspec = \"sidecar:https://u:pw@h/r\"\n"), None, "/p/canvas.toml"),
            ("bad spec", Some("[store]\nspec = \"\"\n"), None, "/p/canvas.toml"),
            ("user unknown key", None, Some("[projects.\"x\"]\nspec = \"in-repo\"\nextra = 1\n"), "/h/stores.toml"),
            (
                "user secret elsewhere",
                None,
                Some("[projects.\"x\"]\nspec = \"s:https://u:pw@h/r\"\n"),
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
            ("/srv/models/x", "/srv/models/x"),
            ("https://user@host/o/r?token=1", "https://host/o/r"),
            ("git@host:o/r.git", "git@host:o/r.git"),
            ("", ""),
        ];
        for (input, want) in table {
            assert_eq!(display_location(input, Some(home)), want, "{input}");
        }
        assert_eq!(display_location("/home/me/code/models", None), "/home/me/code/models");
    }

    #[test]
    fn test_store_env_ignores_relative_values() {
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            StoreEnv::from_lookup(&move |name| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| OsString::from(v)))
        };
        let env = lookup(&[("XDG_CONFIG_HOME", "rel"), ("HOME", "/home/me")]);
        assert_eq!(env.config_home, None);
        assert_eq!(env.user_config_path(), Some(PathBuf::from("/home/me/.config/canvas/stores.toml")));
        let env = lookup(&[("XDG_CONFIG_HOME", "/cfg"), ("HOME", "/home/me")]);
        assert_eq!(env.user_config_path(), Some(PathBuf::from("/cfg/canvas/stores.toml")));
        assert_eq!(lookup(&[]).user_config_path(), None);
    }
}
