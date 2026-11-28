//! `cel plan`: splits a repository into curation units, each small enough for one agent to
//! describe, from the facts of its files.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::Serialize;

use crate::error::Error;
use crate::facts::{FileFacts, ManifestFile, ManifestKind, ReadFile, language_of};
use crate::filter::PathFilter;
use crate::repo::Repo;
use crate::report::Reporter;
use crate::scan::{filter_files, repo_files, working_reader};

/// Version of the plan file layout.
pub const PLAN_FORMAT_VERSION: u32 = 1;
/// Where the plan lives, relative to the git directory. Never under `.cel/`, so a plan is
/// local working state and not part of the model.
const PLAN_PATH: &[&str] = &["cel", "plan.json"];
/// Top-level directories whose code is shared by the components, so they fold into one unit.
const SHARED_DIR_NAMES: &[&str] = &["common", "internal", "lib", "libs", "pkg", "shared", "util", "utils"];
/// A Go `cmd/<name>` directory with a `main.go` is a component even without a manifest of its own.
const GO_CMD_DIR: &str = "cmd";
const SHARED_ID: &str = "shared";
const SHARED_PREFIX: &str = "shared";
const FALLBACK_PREFIX: &str = "unit";

/// How many nodes a unit may produce, from its size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanConfig {
    /// Smallest budget, whatever the unit's size.
    pub min_nodes: u32,
    /// Largest budget; a unit past this size should be split by hand or by a deeper level.
    pub max_nodes: u32,
    /// Files per node of budget, rounded up.
    pub files_per_node: u32,
}

impl Default for PlanConfig {
    fn default() -> Self {
        Self { min_nodes: 5, max_nodes: 40, files_per_node: 10 }
    }
}

impl PlanConfig {
    /// Fails when the bounds are inverted or a divisor is zero.
    pub fn validate(&self) -> Result<(), Error> {
        if self.min_nodes == 0 || self.min_nodes > self.max_nodes || self.files_per_node == 0 {
            return Err(Error::InvalidConfig(format!(
                "plan budget needs 0 < min_nodes ({}) <= max_nodes ({}) and files_per_node ({}) > 0",
                self.min_nodes, self.max_nodes, self.files_per_node
            )));
        }
        Ok(())
    }

    fn budget(&self, file_count: usize) -> Budget {
        let wanted = file_count.div_ceil(self.files_per_node as usize);
        let max_nodes = u32::try_from(wanted).unwrap_or(u32::MAX).clamp(self.min_nodes, self.max_nodes);
        Budget { max_nodes }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitKind {
    /// A directory with a build manifest (or a Go `cmd/<name>` with a `main.go`).
    Component,
    /// A top-level directory with source files that no component owns.
    Directory,
    /// Root-level source files and the shared top-level directories.
    Shared,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Budget {
    pub max_nodes: u32,
}

/// One slice of the repository for a curator to describe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Unit {
    /// `component:<dir>`, `dir:<dir>` or `shared`.
    pub id: String,
    pub kind: UnitKind,
    /// Slug for the ids of nodes the unit produces; unique across the plan.
    pub id_prefix: String,
    /// Globs of the unit's files. Component units own the files under them even where a shared
    /// glob also reaches.
    pub paths: Vec<String>,
    pub facts: FileFacts,
    pub budget: Budget,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Plan {
    pub format_version: u32,
    pub units: Vec<Unit>,
}

fn top_level(path: &str) -> Option<&str> {
    path.split_once('/').map(|(top, _)| top)
}

fn is_under(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
}

/// Lowercase ASCII words joined by `-`; empty input gives `unit`.
fn slug(text: &str) -> String {
    let words: Vec<String> = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    if words.is_empty() { FALLBACK_PREFIX.to_string() } else { words.join("-") }
}

/// Outermost component directories: non-root manifest directories and Go `cmd/<name>` mains,
/// minus any inside another.
fn component_dirs(facts: &FileFacts) -> BTreeSet<String> {
    let mut dirs: BTreeSet<String> = facts.manifests.iter().map(|m| m.dir.clone()).filter(|d| !d.is_empty()).collect();
    let go_mains = facts.entrypoints.iter().filter(|p| p.ends_with("/main.go"));
    for main in go_mains {
        if let Some((dir, _)) = main.rsplit_once('/')
            && dir.split_once('/').is_some_and(|(top, name)| top == GO_CMD_DIR && !name.contains('/'))
        {
            dirs.insert(dir.to_string());
        }
    }
    let all = dirs.clone();
    dirs.retain(|d| !all.iter().any(|other| other != d && is_under(d, other)));
    dirs
}

/// `<base>-2`, `<base>-3`, ...: the first that is not taken.
fn first_free_numbered(base: &str, taken: &BTreeSet<String>) -> String {
    let mut n = 2u32;
    loop {
        let attempt = format!("{base}-{n}");
        if !taken.contains(&attempt) {
            return attempt;
        }
        n += 1;
    }
}

/// Assigns each prefix; the shared unit is served first so it always gets `shared`, then each
/// unit takes its last path segment, then its whole path, then a numeric suffix.
fn assign_prefixes(units: &mut [Unit]) {
    let mut taken = BTreeSet::new();
    let mut order: Vec<usize> = (0..units.len()).collect();
    order.sort_by_key(|i| (units[*i].kind != UnitKind::Shared, units[*i].id.clone()));
    for i in order {
        let path = units[i].id.split_once(':').map_or(units[i].id.as_str(), |(_, p)| p).to_string();
        let last = path.rsplit('/').next().unwrap_or(&path);
        let candidates =
            [if units[i].kind == UnitKind::Shared { SHARED_PREFIX.to_string() } else { slug(last) }, slug(&path)];
        let prefix = candidates
            .iter()
            .find(|c| !taken.contains(*c))
            .cloned()
            .unwrap_or_else(|| first_free_numbered(&candidates[1], &taken));
        taken.insert(prefix.clone());
        units[i].id_prefix = prefix;
    }
}

/// What every unit of one plan is built from.
struct UnitBuilder<'a> {
    /// Files the manifest's include and exclude globs keep: only these are counted.
    kept: BTreeSet<&'a str>,
    /// Root-level build manifests, which describe the build of directory and shared units; a
    /// virtual Cargo workspace builds none of them and is left out.
    root_manifests: Vec<String>,
    config: &'a PlanConfig,
    read: ReadFile<'a>,
}

impl UnitBuilder<'_> {
    /// `members` are every file the unit owns, kept or not. Structure (manifests, entrypoints,
    /// schemas) is read from all of them; counts only from the kept ones. Units that are not
    /// components also get the root manifests.
    fn unit(&self, kind: UnitKind, id: String, paths: Vec<String>, members: &[String]) -> Unit {
        let mut structure = members.to_vec();
        if kind != UnitKind::Component {
            structure.extend(self.root_manifests.iter().cloned());
            structure.sort();
            structure.dedup();
        }
        let counted: Vec<String> = members.iter().filter(|f| self.kept.contains(f.as_str())).cloned().collect();
        let facts = FileFacts::from_parts(&structure, &counted, self.read);
        let budget = self.config.budget(facts.file_count);
        Unit { id, kind, id_prefix: String::new(), paths, facts, budget }
    }
}

/// True for a Cargo manifest with a `[workspace]` and no `[package]`: it builds only its members,
/// which are component units with manifests of their own, so no directory or shared unit is built
/// by it. A manifest that cannot be read or parsed is not taken for one.
fn is_virtual_workspace(manifest: &ManifestFile, read: ReadFile<'_>) -> bool {
    if manifest.kind != ManifestKind::Cargo {
        return false;
    }
    let Some(table) = read(&manifest.path).and_then(|text| text.parse::<toml::Table>().ok()) else {
        return false;
    };
    table.contains_key("workspace") && !table.contains_key("package")
}

/// Partitions the repository into units. `all` is every file (sorted, repo-relative); `kept` the
/// subset the manifest's include and exclude globs keep. Ownership and structure come from `all`
/// so a hidden `main.go` still marks an entrypoint; a unit whose files are all excluded does not
/// exist. Files that no unit takes (docs, assets, top-level directories without source) belong
/// to none.
pub fn build_plan(all: &[String], kept: &[String], config: &PlanConfig, read: ReadFile<'_>) -> Result<Plan, Error> {
    config.validate()?;
    let kept_set: BTreeSet<&str> = kept.iter().map(String::as_str).collect();
    let whole = FileFacts::from_files(all, read);
    let components = component_dirs(&whole);
    let builder = UnitBuilder {
        kept: kept_set.clone(),
        root_manifests: whole
            .manifests
            .iter()
            .filter(|m| m.dir.is_empty() && !is_virtual_workspace(m, read))
            .map(|m| m.path.clone())
            .collect(),
        config,
        read,
    };
    let is_kept_source = |f: &String| kept_set.contains(f.as_str()) && language_of(f).is_some();

    let mut owned: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut by_top: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut shared_files: Vec<String> = Vec::new();
    for file in all {
        if let Some(dir) = components.iter().find(|d| is_under(file, d)) {
            owned.entry(dir.clone()).or_default().push(file.clone());
        } else if let Some(top) = top_level(file) {
            by_top.entry(top.to_string()).or_default().push(file.clone());
        } else if is_kept_source(file) {
            shared_files.push(file.clone());
        }
    }

    let mut units: Vec<Unit> = Vec::new();
    let mut shared_globs: Vec<String> = Vec::new();
    for (top, members) in by_top {
        if !members.iter().any(is_kept_source) {
            continue;
        }
        if SHARED_DIR_NAMES.contains(&top.as_str()) {
            shared_globs.push(format!("{top}/**"));
            shared_files.extend(members);
        } else {
            units.push(builder.unit(UnitKind::Directory, format!("dir:{top}"), vec![format!("{top}/**")], &members));
        }
    }
    for (dir, members) in owned {
        if members.iter().any(|f| kept_set.contains(f.as_str())) {
            units.push(builder.unit(
                UnitKind::Component,
                format!("component:{dir}"),
                vec![format!("{dir}/**")],
                &members,
            ));
        }
    }
    if !shared_files.is_empty() {
        shared_files.sort();
        let mut paths = shared_globs;
        paths.extend(shared_files.iter().filter(|f| !f.contains('/')).cloned());
        paths.sort();
        units.push(builder.unit(UnitKind::Shared, SHARED_ID.to_string(), paths, &shared_files));
    }
    units.sort_by(|a, b| a.id.cmp(&b.id));
    assign_prefixes(&mut units);
    Ok(Plan { format_version: PLAN_FORMAT_VERSION, units })
}

/// The manifest's include and exclude globs as a filter; keeps everything when the repository
/// has no manifest.
pub fn manifest_filter(repo: &Repo) -> Result<PathFilter, Error> {
    match repo.read_working_file(cel_core::MANIFEST_PATH)? {
        Some(text) => {
            let manifest = cel_core::Manifest::from_json(&text)?;
            PathFilter::new(&manifest.extract().include, &manifest.extract().exclude)
        }
        None => Ok(PathFilter::allow_all()),
    }
}

/// The plan of the working tree, as `cel plan` would store it.
pub fn compute_plan(repo: &Repo, reporter: &Reporter) -> Result<Plan, Error> {
    let all = repo_files(repo, reporter)?;
    let kept = filter_files(&all, &manifest_filter(repo)?);
    build_plan(&all, &kept, &PlanConfig::default(), &working_reader(repo))
}

/// Where the plan of `repo` is stored.
pub fn plan_path(repo: &Repo) -> PathBuf {
    PLAN_PATH.iter().fold(repo.git_dir().to_path_buf(), |path, part| path.join(part))
}

/// Writes the plan next to the repository's git data, replacing any earlier plan atomically.
pub fn store_plan(repo: &Repo, plan: &Plan) -> Result<PathBuf, Error> {
    let path = plan_path(repo);
    let text = format!("{}\n", serde_json::to_string_pretty(plan)?);
    cel_app::write_atomic(&path, text.as_bytes())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn plan_of(all: &[String]) -> Result<Plan, Error> {
        build_plan(all, all, &PlanConfig::default(), &|_| None)
    }

    fn ids(plan: &Plan) -> Vec<(String, String)> {
        plan.units.iter().map(|u| (u.id.clone(), u.id_prefix.clone())).collect()
    }

    fn pair(id: &str, prefix: &str) -> (String, String) {
        (id.to_string(), prefix.to_string())
    }

    #[test]
    fn test_plan_layouts_table() {
        type Case = (&'static str, Vec<&'static str>, Vec<(String, String)>);
        let cases: Vec<Case> = vec![
            (
                "rust workspace",
                vec![
                    "Cargo.toml",
                    "crates/core/Cargo.toml",
                    "crates/core/src/lib.rs",
                    "crates/cli/Cargo.toml",
                    "crates/cli/src/main.rs",
                    "README.md",
                ],
                vec![pair("component:crates/cli", "cli"), pair("component:crates/core", "core")],
            ),
            (
                "ts monorepo",
                vec![
                    "package.json",
                    "apps/web/package.json",
                    "apps/web/src/index.ts",
                    "packages/ui/package.json",
                    "packages/ui/src/button.ts",
                    "packages/shared/package.json",
                    "packages/shared/src/a.ts",
                    "scripts/build.js",
                ],
                vec![
                    pair("component:apps/web", "web"),
                    pair("component:packages/shared", "shared"),
                    pair("component:packages/ui", "ui"),
                    pair("dir:scripts", "scripts"),
                ],
            ),
            (
                "go cmd layout",
                vec![
                    "go.mod",
                    "cmd/api/main.go",
                    "cmd/worker/main.go",
                    "internal/store/db.go",
                    "pkg/util/x.go",
                    "main_test.go",
                    "docs/readme.md",
                ],
                vec![
                    pair("component:cmd/api", "api"),
                    pair("component:cmd/worker", "worker"),
                    pair("shared", "shared"),
                ],
            ),
            (
                "mixed",
                vec![
                    "server/go.mod",
                    "server/main.go",
                    "web/package.json",
                    "web/index.ts",
                    "src/lib.py",
                    "docs/a.md",
                    "tools/gen.py",
                    "build.rs",
                ],
                vec![
                    pair("component:server", "server"),
                    pair("component:web", "web"),
                    pair("dir:src", "src"),
                    pair("dir:tools", "tools"),
                    pair("shared", "shared"),
                ],
            ),
            ("nothing to plan", vec!["README.md", "docs/a.md"], vec![]),
        ];
        for (name, input, want) in cases {
            let plan = plan_of(&files(&input)).unwrap();
            assert_eq!(ids(&plan), want, "{name}");
        }
    }

    #[test]
    fn test_plan_nested_manifests_fold_into_outer_component() {
        let input = files(&["app/package.json", "app/a.ts", "app/inner/package.json", "app/inner/b.ts"]);
        let plan = plan_of(&input).unwrap();
        assert_eq!(plan.units.len(), 1);
        assert_eq!(plan.units[0].facts.file_count, 4);
    }

    #[test]
    fn test_plan_shared_paths_list_root_files_and_dirs() {
        let input = files(&["go.mod", "main.go", "lib/a.go", "cmd/x/main.go"]);
        let plan = plan_of(&input).unwrap();
        let shared = plan.units.iter().find(|u| u.kind == UnitKind::Shared).unwrap();
        assert_eq!(shared.paths, ["lib/**", "main.go"]);
        assert_eq!(shared.facts.file_count, 2);
    }

    fn unit_of<'a>(plan: &'a Plan, id: &str) -> &'a Unit {
        plan.units.iter().find(|u| u.id == id).unwrap_or_else(|| panic!("no unit {id}: {:?}", ids(plan)))
    }

    #[test]
    fn test_plan_structure_comes_from_unfiltered_files_and_counts_from_kept_ones() {
        let all = files(&[
            "go.mod",
            "cmd/api/main.go",
            "cmd/api/handler.go",
            "cmd/api/handler_test.go",
            "web/package.json",
            "web/a.ts",
        ]);
        let kept = files(&["go.mod", "cmd/api/handler.go", "web/package.json", "web/a.ts"]);
        let plan = build_plan(&all, &kept, &PlanConfig::default(), &|_| None).unwrap();
        let api = unit_of(&plan, "component:cmd/api");
        assert_eq!(api.facts.entrypoints, ["cmd/api/main.go"], "the hidden main.go still marks the entrypoint");
        assert_eq!(api.facts.file_count, 1, "only kept files are counted");
        assert_eq!(api.facts.languages.values().sum::<usize>(), 1);
    }

    #[test]
    fn test_plan_units_that_are_fully_excluded_do_not_exist() {
        let all = files(&["a/package.json", "a/x.ts", "b/package.json", "b/y.ts", "src/z.ts"]);
        let kept = files(&["b/package.json", "b/y.ts"]);
        let plan = build_plan(&all, &kept, &PlanConfig::default(), &|_| None).unwrap();
        assert_eq!(ids(&plan), [pair("component:b", "b")]);
    }

    #[test]
    fn test_plan_attaches_root_manifests_to_directory_and_shared_units() {
        let input = files(&[
            "package.json",
            "src/index.ts",
            "src/util.ts",
            "lib/a.ts",
            "main.go",
            "go.mod",
            "apps/web/package.json",
            "apps/web/i.ts",
        ]);
        let plan = plan_of(&input).unwrap();
        for id in ["dir:src", "shared"] {
            let manifests: Vec<&str> = unit_of(&plan, id).facts.manifests.iter().map(|m| m.path.as_str()).collect();
            assert_eq!(manifests, ["go.mod", "package.json"], "{id}");
        }
        assert_eq!(unit_of(&plan, "dir:src").facts.entrypoints, ["src/index.ts"], "src/ next to the root manifest");
        assert_eq!(unit_of(&plan, "dir:src").facts.file_count, 2, "manifests are attached, not counted");
        let web: Vec<&str> =
            unit_of(&plan, "component:apps/web").facts.manifests.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(web, ["apps/web/package.json"], "components keep their own manifest only");
    }

    #[test]
    fn test_plan_credits_a_virtual_cargo_workspace_to_no_unit() {
        let input = files(&["Cargo.toml", "crates/a/Cargo.toml", "crates/a/src/lib.rs", "spikes/x.rs", "build.rs"]);
        let manifests_of = |root: &'static str| {
            let read = move |path: &str| (path == "Cargo.toml").then(|| root.to_string());
            let plan = build_plan(&input, &input, &PlanConfig::default(), &read).unwrap();
            ["dir:spikes", "shared"]
                .map(|id| unit_of(&plan, id).facts.manifests.iter().map(|m| m.path.clone()).collect::<Vec<_>>())
        };
        let virtual_root = "[workspace]\nmembers = [\"crates/*\"]\n";
        assert_eq!(
            manifests_of(virtual_root),
            [Vec::<String>::new(), Vec::new()],
            "a virtual manifest builds only members"
        );
        let package_root = "[workspace]\n\n[package]\nname = \"root\"\n";
        assert_eq!(manifests_of(package_root), [vec!["Cargo.toml"], vec!["Cargo.toml"]], "a root package builds them");
        assert_eq!(manifests_of("not toml ["), [vec!["Cargo.toml"], vec!["Cargo.toml"]], "unreadable: kept");
    }

    #[test]
    fn test_plan_budget_table() {
        let config = PlanConfig { min_nodes: 5, max_nodes: 40, files_per_node: 10 };
        for (files, want) in [(1, 5), (50, 5), (51, 6), (200, 20), (400, 40), (100_000, 40)] {
            assert_eq!(config.budget(files).max_nodes, want, "{files} files");
        }
    }

    #[test]
    fn test_plan_config_rejects_bad_bounds() {
        let base = PlanConfig::default();
        let bad = [
            PlanConfig { min_nodes: 0, ..base.clone() },
            PlanConfig { min_nodes: 9, max_nodes: 3, ..base.clone() },
            PlanConfig { files_per_node: 0, ..base },
        ];
        for config in bad {
            assert!(matches!(build_plan(&[], &[], &config, &|_| None), Err(Error::InvalidConfig(_))), "{config:?}");
        }
    }

    #[test]
    fn test_plan_is_deterministic() {
        let input = files(&["b/package.json", "b/x.ts", "a/package.json", "a/y.ts", "lib/z.ts"]);
        let first = plan_of(&input).unwrap();
        let mut reversed = input.clone();
        reversed.sort_by(|a, b| b.cmp(a));
        let second = plan_of(&reversed).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn test_slug_table() {
        for (input, want) in [("Foo_Bar", "foo-bar"), ("crates/core", "crates-core"), ("---", "unit"), ("a.b", "a-b")] {
            assert_eq!(slug(input), want);
        }
    }
}
