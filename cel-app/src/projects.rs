//! The projects one cel server hosts: a registry of `name -> repository path` in the user's config
//! directory (`~/.config/cel/projects.toml`), written by `cel init` and read by the server.
//!
//! The registry says only which projects exist. Where each project keeps its model is still
//! decided by the project's own `cel.toml`, else the user's `stores.toml`, else its `.cel/`.

use std::path::{Path, PathBuf};

use cel_core::validate_plan_name;
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::fsutil::{read_capped, write_atomic};
use crate::store::{StoreEnv, StoreSpec, has_url_password};

const REGISTRY_FILE: &str = "projects.toml";
const USER_CONFIG_DIR: &str = "cel";
/// A registry names a handful of projects.
const MAX_REGISTRY_BYTES: u64 = 256 * 1024;
const MAX_PROJECTS: usize = 256;

/// One project: its name in URLs (`/p/<name>/`) and the repository it serves.
///
/// `cel init` writes entries with a name and a path only. A server that registers projects on
/// behalf of remote callers also records where it cloned the code from (`repo`) and which model
/// store the project uses (`store`, a store spec); both stay absent for an entry whose model
/// lives where the project's own configuration says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectEntry {
    pub name: String,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
}

/// Why a project could not be added.
#[derive(Debug, PartialEq, Eq)]
pub enum RegistryConflict {
    /// The name belongs to the project at this other path.
    NameTaken { name: String, path: PathBuf },
    /// The path is already registered under this other name.
    PathRegistered { name: String },
    /// The name and path are registered, with a different repository or store.
    SettingsDiffer { name: String },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRegistry {
    #[serde(default, rename = "project")]
    projects: Vec<ProjectEntry>,
}

impl ProjectRegistry {
    /// Where the registry lives for `env`; `None` without a config or home directory.
    pub fn path(env: &StoreEnv) -> Option<PathBuf> {
        let base = env.config_home.clone().or_else(|| env.home.as_ref().map(|home| home.join(".config")))?;
        Some(base.join(USER_CONFIG_DIR).join(REGISTRY_FILE))
    }

    /// Reads the registry in `file`; a missing file is an empty registry.
    pub fn load(file: &Path) -> Result<Self, Error> {
        let Some(text) = read_capped(file, MAX_REGISTRY_BYTES)? else {
            return Ok(Self::default());
        };
        Self::parse(&text).map_err(|reason| Error::StoreConfigFile { path: file.display().to_string(), reason })
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let registry: Self = toml::from_str(text).map_err(|e| e.message().to_owned())?;
        registry.validate()?;
        Ok(registry)
    }

    fn validate(&self) -> Result<(), String> {
        if self.projects.len() > MAX_PROJECTS {
            return Err(format!("more than {MAX_PROJECTS} projects"));
        }
        for (index, entry) in self.projects.iter().enumerate() {
            validate_plan_name(&entry.name).map_err(|e| e.to_string())?;
            if let Some(repo) = &entry.repo {
                validate_repo_url(repo).map_err(|reason| format!("project {}: {reason}", entry.name))?;
            }
            if let Some(store) = &entry.store {
                store.parse::<StoreSpec>().map_err(|e| format!("project {}: {e}", entry.name))?;
            }
            if !entry.path.is_absolute() {
                return Err(format!("project {}: the path must be absolute", entry.name));
            }
            if self.projects[..index].iter().any(|other| other.name == entry.name || other.path == entry.path) {
                return Err(format!("project {}: the name or the path appears twice", entry.name));
            }
        }
        Ok(())
    }

    /// Writes the registry to `file`, creating its directory.
    pub fn save(&self, file: &Path) -> Result<(), Error> {
        let text = toml::to_string_pretty(self).map_err(|e| Error::Store(Box::new(e)))?;
        write_atomic(file, text.as_bytes())
    }

    pub fn entries(&self) -> &[ProjectEntry] {
        &self.projects
    }

    pub fn get(&self, name: &str) -> Option<&ProjectEntry> {
        self.projects.iter().find(|entry| entry.name == name)
    }

    pub fn by_path(&self, path: &Path) -> Option<&ProjectEntry> {
        self.projects.iter().find(|entry| entry.path == path)
    }

    /// Adds `entry`. Registering the same entry again changes nothing. A name or path that belongs
    /// to another entry is a conflict the caller resolves (rename, or ask the person).
    pub fn add(&mut self, entry: ProjectEntry) -> Result<(), RegistryConflict> {
        if let Some(existing) = self.by_path(&entry.path) {
            return if existing.name != entry.name {
                Err(RegistryConflict::PathRegistered { name: existing.name.clone() })
            } else if *existing == entry {
                Ok(())
            } else {
                Err(RegistryConflict::SettingsDiffer { name: entry.name })
            };
        }
        if let Some(existing) = self.get(&entry.name) {
            return Err(RegistryConflict::NameTaken { name: entry.name, path: existing.path.clone() });
        }
        self.projects.push(entry);
        self.projects.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(())
    }

    /// Removes the project `name`; whether there was one.
    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.projects.len();
        self.projects.retain(|entry| entry.name != name);
        self.projects.len() != before
    }
}

/// Longest repository URL a registration may carry.
const MAX_REPO_URL_LEN: usize = 2048;

/// Whether `url` is a remote a server may clone: `https://` and `git://` URLs without credentials,
/// `ssh://` URLs and scp-style `user@host:path`. Local paths, `file:` and helper-backed schemes
/// (`ext::`) are refused, so a caller cannot make the server read its own filesystem. Credentials
/// in an https or git URL are refused: the URL is written to the registry in clear text, so a
/// private repository is reached with a key or credential helper configured on the server.
pub fn validate_repo_url(url: &str) -> Result<(), &'static str> {
    if url.is_empty() || url.len() > MAX_REPO_URL_LEN {
        return Err("the repository URL must be 1 to 2048 characters");
    }
    if url.starts_with('-') || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("the repository URL must not start with '-' or contain whitespace");
    }
    if has_url_password(url) {
        return Err("the repository URL must not carry a password");
    }
    let carries_userinfo =
        |rest: &str| rest.split(['/', '?', '#']).next().is_some_and(|authority| authority.contains('@'));
    let has_remote_scheme = url.strip_prefix("ssh://").is_some()
        || ["https://", "git://"]
            .iter()
            .any(|scheme| url.strip_prefix(scheme).is_some_and(|rest| !carries_userinfo(rest)));
    let is_scp_style = !url.contains("://")
        && url
            .split_once(':')
            .is_some_and(|(host, path)| host.contains('@') && !host.contains('/') && !path.is_empty());
    if has_remote_scheme || is_scp_style {
        Ok(())
    } else {
        Err("the repository URL must be https:// or git:// without credentials, ssh://, or user@host:path")
    }
}

/// A project name for the repository at `path`: the manifest's project name when it has one, else
/// the directory's name, with every character a name may not hold turned into `-`. Never empty
/// and always valid.
pub fn suggest_project_name(path: &Path, manifest_name: Option<&str>) -> String {
    let raw = manifest_name
        .filter(|name| !name.trim().is_empty())
        .or_else(|| path.file_name().and_then(|name| name.to_str()))
        .unwrap_or("project");
    let mut name: String =
        raw.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' }).collect();
    name = name.trim_matches(|c: char| !c.is_ascii_alphanumeric()).replace("..", "-");
    if name.is_empty() {
        name = "project".to_owned();
    }
    name.truncate(cel_core::MAX_PLAN_NAME_LEN);
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, path: &str) -> ProjectEntry {
        ProjectEntry { name: name.to_owned(), path: PathBuf::from(path), repo: None, store: None }
    }

    #[test]
    fn test_add_is_idempotent_and_reports_conflicts() {
        let mut registry = ProjectRegistry::default();
        registry.add(entry("api", "/work/api")).expect("add");
        registry.add(entry("api", "/work/api")).expect("same again");
        assert_eq!(registry.entries().len(), 1);
        assert_eq!(
            registry.add(entry("api", "/other/api")),
            Err(RegistryConflict::NameTaken { name: "api".into(), path: "/work/api".into() })
        );
        assert_eq!(
            registry.add(entry("renamed", "/work/api")),
            Err(RegistryConflict::PathRegistered { name: "api".into() })
        );
        assert!(registry.remove("api") && !registry.remove("api"));
    }

    #[test]
    fn test_registry_round_trips_through_toml_and_refuses_bad_files() {
        let mut registry = ProjectRegistry::default();
        registry.add(entry("web", "/work/web")).expect("add");
        registry.add(entry("api", "/work/api")).expect("add");
        let text = toml::to_string_pretty(&registry).expect("serialize");
        let back = ProjectRegistry::parse(&text).expect("parse");
        assert_eq!(back, registry);
        assert_eq!(back.entries()[0].name, "api", "kept sorted by name");
        for (bad, why) in [
            ("[[project]]\nname = \"../x\"\npath = \"/a\"\n", "name"),
            ("[[project]]\nname = \"a\"\npath = \"rel\"\n", "absolute"),
            ("[[project]]\nname = \"a\"\npath = \"/a\"\n[[project]]\nname = \"a\"\npath = \"/b\"\n", "twice"),
            ("[[project]]\nname = \"a\"\npath = \"/a\"\nextra = 1\n", "extra"),
        ] {
            assert!(ProjectRegistry::parse(bad).is_err(), "{why}");
        }
    }

    #[test]
    fn test_add_refuses_the_same_project_with_other_settings() {
        let mut registry = ProjectRegistry::default();
        let mut cloned = entry("api", "/data/repos/api");
        cloned.repo = Some("https://github.com/acme/api".into());
        registry.add(cloned.clone()).expect("add");
        registry.add(cloned).expect("same again");
        let mut other = entry("api", "/data/repos/api");
        other.repo = Some("https://github.com/acme/other".into());
        assert_eq!(registry.add(other), Err(RegistryConflict::SettingsDiffer { name: "api".into() }));
    }

    #[test]
    fn test_registry_keeps_repo_and_store_and_refuses_bad_ones() {
        let text = "[[project]]\nname = \"a\"\npath = \"/a\"\nrepo = \"https://h/x\"\nstore = \"local-dir:/m\"\n";
        let registry = ProjectRegistry::parse(text).expect("parse");
        assert_eq!(registry.entries()[0].repo.as_deref(), Some("https://h/x"));
        assert_eq!(registry.entries()[0].store.as_deref(), Some("local-dir:/m"));
        for bad in [
            "[[project]]\nname = \"a\"\npath = \"/a\"\nrepo = \"/etc\"\n",
            "[[project]]\nname = \"a\"\npath = \"/a\"\nstore = \"Not A Store\"\n",
        ] {
            assert!(ProjectRegistry::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn test_repo_urls_name_only_remotes_without_passwords() {
        for good in [
            "https://github.com/acme/api.git",
            "ssh://git@host/acme/api",
            "git://host/acme/api",
            "git@github.com:acme/api.git",
        ] {
            assert!(validate_repo_url(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "/srv/repos/api",
            "file:///srv/repos/api",
            "ext::sh -c id",
            "-oProxyCommand=id",
            "https://u:secret@host/x",
            "https://token@github.com/acme/api",
            "host:path",
            "https://host/a b",
            "http://host/x",
        ] {
            assert!(validate_repo_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn test_registry_file_is_created_on_save_and_a_missing_file_is_empty() {
        let dir = std::env::temp_dir().join(format!("cel-registry-{}", std::process::id()));
        let file = dir.join("cel").join("projects.toml");
        assert!(ProjectRegistry::load(&file).expect("missing is empty").entries().is_empty());
        let mut registry = ProjectRegistry::default();
        registry.add(entry("api", "/work/api")).expect("add");
        registry.save(&file).expect("save");
        assert_eq!(ProjectRegistry::load(&file).expect("load"), registry);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn test_suggested_names_are_valid() {
        for (path, manifest, want) in [
            ("/work/my app", None, "my-app"),
            ("/work/api", Some("Billing API"), "Billing-API"),
            ("/work/..", None, "project"),
            ("/", None, "project"),
            ("/work/-x-", None, "x"),
        ] {
            let name = suggest_project_name(Path::new(path), manifest);
            assert_eq!(name, want, "{path}");
            assert!(validate_plan_name(&name).is_ok());
        }
    }
}
