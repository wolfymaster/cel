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
use crate::store::StoreEnv;

const REGISTRY_FILE: &str = "projects.toml";
const USER_CONFIG_DIR: &str = "cel";
/// A registry names a handful of projects.
const MAX_REGISTRY_BYTES: u64 = 256 * 1024;
const MAX_PROJECTS: usize = 256;

/// One project: its name in URLs (`/p/<name>/`) and the repository it serves.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectEntry {
    pub name: String,
    pub path: PathBuf,
}

/// Why a project could not be added.
#[derive(Debug, PartialEq, Eq)]
pub enum RegistryConflict {
    /// The name belongs to the project at this other path.
    NameTaken { name: String, path: PathBuf },
    /// The path is already registered under this other name.
    PathRegistered { name: String },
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

    /// Adds `entry`. Registering the same name and path again changes nothing. A name or path that
    /// belongs to another entry is a conflict the caller resolves (rename, or ask the person).
    pub fn add(&mut self, entry: ProjectEntry) -> Result<(), RegistryConflict> {
        if let Some(existing) = self.by_path(&entry.path) {
            return if existing.name == entry.name {
                Ok(())
            } else {
                Err(RegistryConflict::PathRegistered { name: existing.name.clone() })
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
        ProjectEntry { name: name.to_owned(), path: PathBuf::from(path) }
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
