use std::collections::{BTreeMap, BTreeSet};

use globset::GlobBuilder;
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::extraction::Snapshot;
use crate::language::ConfigWarning;

pub(crate) const CARGO_TOML: &str = "Cargo.toml";
const DEFAULT_LIB_PATH: &str = "src/lib.rs";
const DEFAULT_BUILD_SCRIPT: &str = "build.rs";
/// Cargo's build output directory, beside a `Cargo.toml`.
pub(super) const TARGET_DIR: &str = "target";

#[derive(Deserialize)]
struct Manifest {
    package: Option<Package>,
    lib: Option<Target>,
    #[serde(default)]
    bin: Vec<Target>,
    #[serde(default)]
    test: Vec<Target>,
    #[serde(default)]
    example: Vec<Target>,
    #[serde(default)]
    bench: Vec<Target>,
    workspace: Option<Workspace>,
    #[serde(default)]
    dependencies: BTreeMap<String, Dep>,
    #[serde(default, rename = "dev-dependencies", alias = "dev_dependencies")]
    dev_dependencies: BTreeMap<String, Dep>,
    #[serde(default)]
    target: BTreeMap<String, TargetDeps>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    build: Option<Build>,
    autobins: Option<bool>,
    autotests: Option<bool>,
    autoexamples: Option<bool>,
    autobenches: Option<bool>,
}

/// `package.build`: `false` disables the build script, a string names it.
#[derive(Deserialize)]
#[serde(untagged)]
enum Build {
    Enabled(bool),
    Path(String),
}

#[derive(Deserialize)]
struct Target {
    name: Option<String>,
    path: Option<String>,
}

#[derive(Deserialize, Default)]
struct Workspace {
    #[serde(default)]
    members: Vec<String>,
    #[serde(default)]
    dependencies: BTreeMap<String, Dep>,
}

#[derive(Deserialize, Default)]
struct TargetDeps {
    #[serde(default)]
    dependencies: BTreeMap<String, Dep>,
    #[serde(default, rename = "dev-dependencies", alias = "dev_dependencies")]
    dev_dependencies: BTreeMap<String, Dep>,
}

/// A dependency entry: a bare version string or a table.
#[derive(Deserialize, Clone)]
#[serde(untagged)]
enum Dep {
    Detailed(DepDetail),
    Version(IgnoredAny),
}

#[derive(Deserialize, Clone, Default)]
struct DepDetail {
    package: Option<String>,
    path: Option<String>,
    workspace: Option<bool>,
}

/// The four kinds of Cargo target besides the library.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetKind {
    Bin,
    Test,
    Example,
    Bench,
}

impl TargetKind {
    const ALL: [TargetKind; 4] = [TargetKind::Bin, TargetKind::Test, TargetKind::Example, TargetKind::Bench];

    /// Directory holding this kind's conventional roots.
    fn dir(self) -> &'static str {
        match self {
            TargetKind::Bin => "src/bin",
            TargetKind::Test => "tests",
            TargetKind::Example => "examples",
            TargetKind::Bench => "benches",
        }
    }

    /// Tests, examples and benches see `[dev-dependencies]`; binaries do not.
    fn is_dev(self) -> bool {
        self != TargetKind::Bin
    }

    fn auto(self, package: &Package) -> bool {
        match self {
            TargetKind::Bin => package.autobins,
            TargetKind::Test => package.autotests,
            TargetKind::Example => package.autoexamples,
            TargetKind::Bench => package.autobenches,
        }
        .unwrap_or(true)
    }

    fn declared(self, manifest: &Manifest) -> &[Target] {
        match self {
            TargetKind::Bin => &manifest.bin,
            TargetKind::Test => &manifest.test,
            TargetKind::Example => &manifest.example,
            TargetKind::Bench => &manifest.bench,
        }
    }

    /// Whether `rest` (relative to the crate directory) is a conventional root of this kind:
    /// `<dir>/*.rs` or `<dir>/*/main.rs`, and `src/main.rs` for binaries.
    fn is_conventional(self, rest: &str) -> bool {
        let parts: Vec<&str> = rest.split('/').collect();
        let under: Vec<&str> = self.dir().split('/').collect();
        if self == TargetKind::Bin && rest == "src/main.rs" {
            return true;
        }
        let Some(tail) = parts.strip_prefix(under.as_slice()) else {
            return false;
        };
        match tail {
            [file] => file.ends_with(".rs"),
            [_, "main.rs"] => true,
            _ => false,
        }
    }
}

/// A crate root other than the library. `dev` roots (tests, examples, benches) also see
/// `[dev-dependencies]`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Root {
    pub file: String,
    pub dev: bool,
}

/// A dependency that maps to another crate of the repository: `name` is how the depending crate
/// writes it in `use` paths (a `package =` rename included), `crate_index` indexes `Discovery::crates`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Dependency {
    pub name: String,
    pub crate_index: usize,
    pub dev: bool,
}

/// A Cargo package found in the snapshot. `lib_root`, `roots` and `build_script` are repo-relative
/// paths; the roots exist in the snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RustCrate {
    /// The name other crates `use`: the package (or `[lib]`) name with `-` turned into `_`.
    pub name: String,
    pub package: String,
    /// Repo-relative directory of the `Cargo.toml`; empty at the repository root.
    pub dir: String,
    pub lib_root: Option<String>,
    pub roots: Vec<Root>,
    pub build_script: Option<String>,
    /// Dependencies on other crates of the repository only.
    pub dependencies: Vec<Dependency>,
}

/// What the manifests of a snapshot say.
#[derive(Debug, Default)]
pub(super) struct Discovery {
    pub crates: Vec<RustCrate>,
    /// Cargo's `target` directory beside every manifest, as a path prefix ending in `/`.
    pub target_prefixes: Vec<String>,
    pub warnings: Vec<ConfigWarning>,
}

/// Joins `rel` onto `dir` (both `/`-separated), resolving `.` and `..`. `None` when the result
/// climbs above the repository root.
pub(super) fn join_path(dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in dir.split('/').chain(rel.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

pub(super) fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn warning(manifest: &str, reason: impl Into<String>) -> ConfigWarning {
    ConfigWarning { manifest: manifest.to_string(), reason: reason.into() }
}

fn normalize_name(name: &str) -> String {
    name.replace('-', "_")
}

struct Parsed {
    path: String,
    dir: String,
    manifest: Manifest,
}

/// Reads every `Cargo.toml` in the snapshot, except those inside another manifest's `target`
/// directory. A manifest without `[package]` (a pure workspace) only has its members checked and
/// supplies `[workspace.dependencies]`. A manifest that does not parse, names a missing target
/// file, or lists a workspace member that matches no crate becomes a warning.
pub(super) fn discover(snapshot: &Snapshot) -> Discovery {
    let mut discovery = Discovery::default();
    let manifest_paths: Vec<&String> = snapshot.keys().filter(|p| p.rsplit('/').next() == Some(CARGO_TOML)).collect();
    let manifest_dirs: BTreeSet<&str> = manifest_paths.iter().map(|p| parent_dir(p)).collect();
    discovery.target_prefixes =
        manifest_dirs.iter().filter_map(|dir| join_path(dir, TARGET_DIR)).map(|target| format!("{target}/")).collect();

    let mut parsed: Vec<Parsed> = Vec::new();
    for path in manifest_paths {
        if discovery.target_prefixes.iter().any(|prefix| path.starts_with(prefix.as_str())) {
            continue;
        }
        match toml::from_str::<Manifest>(&snapshot[path]) {
            Ok(manifest) => parsed.push(Parsed { path: path.clone(), dir: parent_dir(path).to_string(), manifest }),
            Err(err) => discovery.warnings.push(warning(path, err.message().to_string())),
        }
    }

    let mut owners: Vec<&Parsed> = Vec::new();
    for p in &parsed {
        if let Some(package) = &p.manifest.package {
            let (krate, warnings) = build_crate(snapshot, p, package);
            discovery.crates.push(krate);
            discovery.warnings.extend(warnings);
            owners.push(p);
        }
    }
    for (index, p) in owners.iter().enumerate() {
        let dependencies = link_dependencies(p, &parsed, &discovery.crates);
        discovery.crates[index].dependencies = dependencies;
    }
    for p in &parsed {
        if let Some(workspace) = &p.manifest.workspace {
            for member in &workspace.members {
                match member_matches_a_crate(&p.dir, member, &discovery.crates) {
                    Ok(true) => {}
                    Ok(false) => discovery
                        .warnings
                        .push(warning(&p.path, format!("workspace member {member:?} matches no crate"))),
                    Err(reason) => discovery.warnings.push(warning(&p.path, reason)),
                }
            }
        }
    }
    discovery
}

fn build_crate(snapshot: &Snapshot, parsed: &Parsed, package: &Package) -> (RustCrate, Vec<ConfigWarning>) {
    let (dir, manifest) = (&parsed.dir, &parsed.manifest);
    let mut warnings = Vec::new();
    let lib_name = manifest.lib.as_ref().and_then(|lib| lib.name.clone());
    let name = normalize_name(&lib_name.unwrap_or_else(|| package.name.clone()));
    let explicit_lib = manifest.lib.as_ref().and_then(|lib| lib.path.as_deref());
    let lib_root = join_path(dir, explicit_lib.unwrap_or(DEFAULT_LIB_PATH)).filter(|p| snapshot.contains_key(p));
    if explicit_lib.is_some() && lib_root.is_none() {
        warnings.push(warning(&parsed.path, "[lib] path names no file"));
    }

    let mut roots = BTreeSet::new();
    let prefix = if dir.is_empty() { String::new() } else { format!("{dir}/") };
    for kind in TargetKind::ALL {
        if kind.auto(package) {
            for key in snapshot.keys() {
                if key.strip_prefix(&prefix).is_some_and(|rest| kind.is_conventional(rest)) {
                    roots.insert(Root { file: key.clone(), dev: kind.is_dev() });
                }
            }
        }
        for target in kind.declared(manifest) {
            match declared_root(snapshot, dir, kind, &package.name, target) {
                Some(file) => {
                    roots.insert(Root { file, dev: kind.is_dev() });
                }
                None => {
                    warnings.push(warning(&parsed.path, format!("target {:?} names no file", target_label(target))))
                }
            }
        }
    }

    let build_script = match &package.build {
        None | Some(Build::Enabled(true)) => join_path(dir, DEFAULT_BUILD_SCRIPT),
        Some(Build::Enabled(false)) => None,
        Some(Build::Path(path)) => join_path(dir, path),
    };
    let krate = RustCrate {
        name,
        package: package.name.clone(),
        dir: dir.clone(),
        lib_root,
        roots: roots.into_iter().collect(),
        build_script,
        dependencies: Vec::new(),
    };
    (krate, warnings)
}

fn target_label(target: &Target) -> &str {
    target.path.as_deref().or(target.name.as_deref()).unwrap_or("")
}

/// The file of a declared `[[bin]]`/`[[test]]`/`[[example]]`/`[[bench]]`: its `path`, or the
/// conventional location for its `name`.
fn declared_root(snapshot: &Snapshot, dir: &str, kind: TargetKind, package: &str, target: &Target) -> Option<String> {
    if let Some(path) = &target.path {
        return join_path(dir, path).filter(|p| snapshot.contains_key(p));
    }
    let name = target.name.as_deref()?;
    let base = kind.dir();
    let mut candidates = vec![format!("{base}/{name}.rs"), format!("{base}/{name}/main.rs")];
    if kind == TargetKind::Bin && name == package {
        candidates.push("src/main.rs".to_string());
    }
    candidates.iter().filter_map(|c| join_path(dir, c)).find(|p| snapshot.contains_key(p))
}

/// The dependencies of `owner` that name a crate of the repository, found by `path` (strongest) or
/// by package name. `workspace = true` entries take their path and package from the enclosing
/// workspace's `[workspace.dependencies]`.
fn link_dependencies(owner: &Parsed, parsed: &[Parsed], crates: &[RustCrate]) -> Vec<Dependency> {
    let manifest = &owner.manifest;
    let workspace = parsed
        .iter()
        .filter(|p| p.manifest.workspace.is_some())
        .filter(|p| p.dir.is_empty() || owner.dir == p.dir || owner.dir.starts_with(&format!("{}/", p.dir)))
        .max_by_key(|p| p.dir.len());
    let tables = std::iter::once((&manifest.dependencies, false))
        .chain(std::iter::once((&manifest.dev_dependencies, true)))
        .chain(manifest.target.values().flat_map(|t| [(&t.dependencies, false), (&t.dev_dependencies, true)]));
    let mut out = Vec::new();
    for (table, dev) in tables {
        for (key, dep) in table {
            let (detail, base) = match dep {
                Dep::Detailed(d) if d.workspace == Some(true) => {
                    let inherited = workspace.and_then(|w| w.manifest.workspace.as_ref()?.dependencies.get(key));
                    let detail = match inherited {
                        Some(Dep::Detailed(d)) => d.clone(),
                        _ => DepDetail::default(),
                    };
                    (detail, workspace.map_or("", |w| w.dir.as_str()))
                }
                Dep::Detailed(d) => (d.clone(), owner.dir.as_str()),
                Dep::Version(_) => (DepDetail::default(), owner.dir.as_str()),
            };
            let package = normalize_name(detail.package.as_deref().unwrap_or(key));
            let by_path = detail
                .path
                .as_deref()
                .and_then(|p| join_path(base, p))
                .and_then(|d| crates.iter().position(|c| c.dir == d));
            let found = by_path.or_else(|| crates.iter().position(|c| normalize_name(&c.package) == package));
            if let Some(crate_index) = found.filter(|&i| crates[i].dir != owner.dir) {
                out.push(Dependency { name: normalize_name(key), crate_index, dev });
            }
        }
    }
    out
}

/// Whether `member` (a path or glob relative to `workspace_dir`) matches some crate directory. An
/// invalid glob is an `Err` with the parser's message.
fn member_matches_a_crate(workspace_dir: &str, member: &str, crates: &[RustCrate]) -> Result<bool, String> {
    let Some(pattern) = join_path(workspace_dir, member) else {
        return Ok(false);
    };
    let glob = GlobBuilder::new(&pattern)
        .literal_separator(true)
        .build()
        .map_err(|err| format!("workspace member {member:?} is not a valid pattern: {err}"))?;
    let matcher = glob.compile_matcher();
    Ok(crates.iter().any(|c| matcher.is_match(&c.dir)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(files: &[(&str, &str)]) -> Snapshot {
        files.iter().map(|(p, t)| (p.to_string(), t.to_string())).collect()
    }

    fn roots(krate: &RustCrate) -> Vec<&str> {
        krate.roots.iter().map(|r| r.file.as_str()).collect()
    }

    #[test]
    fn test_join_path_table() {
        for (dir, rel, want) in [
            ("", "src/lib.rs", Some("src/lib.rs")),
            ("a/b", "../c.rs", Some("a/c.rs")),
            ("a", "./x/./y.rs", Some("a/x/y.rs")),
            ("a", "../../x.rs", None),
            ("", "../x.rs", None),
        ] {
            assert_eq!(join_path(dir, rel).as_deref(), want, "{dir} + {rel}");
        }
    }

    #[test]
    fn test_discover_crate_table() {
        struct Case {
            name: &'static str,
            files: Vec<(&'static str, &'static str)>,
            crate_name: &'static str,
            lib: Option<&'static str>,
            roots: Vec<&'static str>,
        }
        let cases = [
            Case {
                name: "hyphenated package name",
                files: vec![("Cargo.toml", "[package]\nname = \"core-lib\"\n"), ("src/lib.rs", "")],
                crate_name: "core_lib",
                lib: Some("src/lib.rs"),
                roots: vec![],
            },
            Case {
                name: "lib name overrides package name",
                files: vec![("Cargo.toml", "[package]\nname = \"a-b\"\n[lib]\nname = \"other\"\n"), ("src/lib.rs", "")],
                crate_name: "other",
                lib: Some("src/lib.rs"),
                roots: vec![],
            },
            Case {
                name: "lib path and bin path",
                files: vec![
                    (
                        "c/Cargo.toml",
                        "[package]\nname = \"c\"\n[lib]\npath = \"core/l.rs\"\n[[bin]]\nname = \"t\"\npath = \"tools/t.rs\"\n",
                    ),
                    ("c/core/l.rs", ""),
                    ("c/tools/t.rs", ""),
                ],
                crate_name: "c",
                lib: Some("c/core/l.rs"),
                roots: vec!["c/tools/t.rs"],
            },
            Case {
                name: "several declared bins",
                files: vec![
                    (
                        "Cargo.toml",
                        "[package]\nname = \"p\"\n[[bin]]\nname = \"a\"\npath = \"x/a.rs\"\n[[bin]]\nname = \"b\"\npath = \"x/b.rs\"\n",
                    ),
                    ("x/a.rs", ""),
                    ("x/b.rs", ""),
                ],
                crate_name: "p",
                lib: None,
                roots: vec!["x/a.rs", "x/b.rs"],
            },
            Case {
                name: "conventional roots",
                files: vec![
                    ("Cargo.toml", "[package]\nname = \"p\"\n"),
                    ("src/main.rs", ""),
                    ("src/bin/x.rs", ""),
                    ("src/bin/y/main.rs", ""),
                    ("src/bin/y/helper.rs", ""),
                    ("tests/t.rs", ""),
                    ("tests/dir/main.rs", ""),
                    ("tests/dir/other.rs", ""),
                    ("tests/common/mod.rs", ""),
                    ("examples/e.rs", ""),
                    ("examples/big/main.rs", ""),
                    ("benches/b.rs", ""),
                    ("benches/heavy/main.rs", ""),
                    ("src/util.rs", ""),
                ],
                crate_name: "p",
                lib: None,
                roots: vec![
                    "benches/b.rs",
                    "benches/heavy/main.rs",
                    "examples/big/main.rs",
                    "examples/e.rs",
                    "src/bin/x.rs",
                    "src/bin/y/main.rs",
                    "src/main.rs",
                    "tests/dir/main.rs",
                    "tests/t.rs",
                ],
            },
            Case {
                name: "declared test, example and bench targets by path and by name",
                files: vec![
                    (
                        "Cargo.toml",
                        "[package]\nname = \"p\"\nautotests = false\nautoexamples = false\nautobenches = false\n[[test]]\nname = \"it\"\npath = \"checks/it.rs\"\n[[example]]\nname = \"demo\"\n[[bench]]\nname = \"speed\"\n",
                    ),
                    ("checks/it.rs", ""),
                    ("tests/ignored.rs", ""),
                    ("examples/demo.rs", ""),
                    ("examples/ignored.rs", ""),
                    ("benches/speed/main.rs", ""),
                    ("benches/ignored.rs", ""),
                ],
                crate_name: "p",
                lib: None,
                roots: vec!["benches/speed/main.rs", "checks/it.rs", "examples/demo.rs"],
            },
            Case {
                name: "autobins = false leaves undeclared binaries out",
                files: vec![
                    ("Cargo.toml", "[package]\nname = \"p\"\nautobins = false\n[[bin]]\nname = \"p\"\n"),
                    ("src/main.rs", ""),
                    ("src/bin/x.rs", ""),
                ],
                crate_name: "p",
                lib: None,
                roots: vec!["src/main.rs"],
            },
        ];
        for case in cases {
            let found = discover(&snapshot(&case.files));
            assert!(found.warnings.is_empty(), "{}: {:?}", case.name, found.warnings);
            assert_eq!(found.crates.len(), 1, "{}", case.name);
            assert_eq!(found.crates[0].name, case.crate_name, "{}", case.name);
            assert_eq!(found.crates[0].lib_root.as_deref(), case.lib, "{}", case.name);
            assert_eq!(roots(&found.crates[0]), case.roots, "{}", case.name);
        }
    }

    #[test]
    fn test_discover_root_kinds_mark_dev_roots() {
        let files = [
            ("Cargo.toml", "[package]\nname = \"p\"\n"),
            ("src/main.rs", ""),
            ("tests/t.rs", ""),
            ("examples/e.rs", ""),
        ];
        let found = discover(&snapshot(&files));
        let dev: Vec<(&str, bool)> = found.crates[0].roots.iter().map(|r| (r.file.as_str(), r.dev)).collect();
        assert_eq!(dev, [("examples/e.rs", true), ("src/main.rs", false), ("tests/t.rs", true)]);
    }

    #[test]
    fn test_discover_build_script_table() {
        for (name, manifest, want) in [
            ("default", "[package]\nname = \"p\"\n", Some("build.rs")),
            ("enabled", "[package]\nname = \"p\"\nbuild = true\n", Some("build.rs")),
            ("disabled", "[package]\nname = \"p\"\nbuild = false\n", None),
            ("custom path", "[package]\nname = \"p\"\nbuild = \"tools/b.rs\"\n", Some("tools/b.rs")),
        ] {
            let found = discover(&snapshot(&[("Cargo.toml", manifest)]));
            assert_eq!(found.crates[0].build_script.as_deref(), want, "{name}");
        }
    }

    #[test]
    fn test_discover_warning_table() {
        let cases = [
            ("malformed toml", vec![("Cargo.toml", "[package\nname")], "Cargo.toml", ""),
            ("package without a name", vec![("a/Cargo.toml", "[package]\nversion = \"1\"\n")], "a/Cargo.toml", "name"),
            (
                "lib path names no file",
                vec![("Cargo.toml", "[package]\nname = \"a\"\n[lib]\npath = \"nope.rs\"\n")],
                "Cargo.toml",
                "[lib]",
            ),
            (
                "bin path names no file",
                vec![("Cargo.toml", "[package]\nname = \"a\"\n[[bin]]\nname = \"b\"\npath = \"nope.rs\"\n")],
                "Cargo.toml",
                "nope.rs",
            ),
            (
                "workspace member matches nothing",
                vec![("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n")],
                "Cargo.toml",
                "matches no crate",
            ),
            (
                "workspace member is an invalid glob",
                vec![("Cargo.toml", "[workspace]\nmembers = [\"crates/[\"]\n")],
                "Cargo.toml",
                "not a valid pattern",
            ),
        ];
        for (name, files, manifest, fragment) in cases {
            let found = discover(&snapshot(&files));
            assert_eq!(found.warnings.len(), 1, "{name}: {:?}", found.warnings);
            assert_eq!(found.warnings[0].manifest, manifest, "{name}");
            assert!(found.warnings[0].reason.contains(fragment), "{name}: {}", found.warnings[0].reason);
        }
    }

    #[test]
    fn test_discover_workspace_members_glob_matches_crates() {
        let files = [
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\", \"tools/cli\"]\n"),
            ("crates/a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("crates/a/src/lib.rs", ""),
            ("tools/cli/Cargo.toml", "[package]\nname = \"cli\"\n"),
        ];
        let found = discover(&snapshot(&files));
        assert!(found.warnings.is_empty(), "{:?}", found.warnings);
        assert_eq!(found.crates.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["a", "cli"]);
    }

    #[test]
    fn test_discover_dependency_table() {
        let files = [
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nshared = { path = \"crates/shared\" }\nrenamed = { package = \"other-lib\", path = \"crates/other\" }\n",
            ),
            (
                "crates/app/Cargo.toml",
                "[package]\nname = \"app\"\n[dependencies]\nshared = { workspace = true }\nrenamed = { workspace = true }\nlocal = { package = \"other-lib\", path = \"../other\" }\nserde = \"1\"\nby-name = \"1\"\n[dev-dependencies]\ntest-util = { path = \"../util\" }\n[target.'cfg(unix)'.dependencies]\nonly-unix = { package = \"unix_lib\", path = \"../unix\" }\n",
            ),
            ("crates/shared/Cargo.toml", "[package]\nname = \"shared\"\n"),
            ("crates/other/Cargo.toml", "[package]\nname = \"other-lib\"\n"),
            ("crates/util/Cargo.toml", "[package]\nname = \"util\"\n"),
            ("crates/unix/Cargo.toml", "[package]\nname = \"unix_lib\"\n"),
            ("crates/by-name/Cargo.toml", "[package]\nname = \"by-name\"\n"),
        ];
        let found = discover(&snapshot(&files));
        assert!(found.warnings.is_empty(), "{:?}", found.warnings);
        let app = found.crates.iter().find(|c| c.package == "app").unwrap();
        let mut deps: Vec<(String, String, bool)> = app
            .dependencies
            .iter()
            .map(|d| (d.name.clone(), found.crates[d.crate_index].package.clone(), d.dev))
            .collect();
        deps.sort();
        let want = [
            ("by_name", "by-name", false),
            ("local", "other-lib", false),
            ("only_unix", "unix_lib", false),
            ("renamed", "other-lib", false),
            ("shared", "shared", false),
            ("test_util", "util", true),
        ];
        let want: Vec<(String, String, bool)> =
            want.iter().map(|(a, b, c)| (a.to_string(), b.to_string(), *c)).collect();
        assert_eq!(deps, want);
    }

    #[test]
    fn test_discover_ignores_manifests_inside_target() {
        let files = [
            ("Cargo.toml", "[package]\nname = \"a\"\n"),
            ("target/package/a-1.0/Cargo.toml", "[package]\nname = \"a\"\n"),
        ];
        let found = discover(&snapshot(&files));
        assert_eq!(found.crates.len(), 1);
        assert_eq!(found.target_prefixes, ["target/", "target/package/a-1.0/target/"]);
    }
}
