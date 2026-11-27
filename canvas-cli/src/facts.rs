//! Deterministic facts about a repository's files: languages, build manifests, entrypoints and
//! schema files. Everything here is a pure function of the file list and the text of a few
//! files, so the same checkout always yields the same facts.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use canvas_extract::{Language as ExtractLanguage, Registry, Snapshot, normalize_source};
use serde::Serialize;

use crate::error::Error;
use crate::report::Reporter;

/// Directory holding the model; never part of the repository's own facts.
pub const MODEL_DIR: &str = ".canvas";

/// A source language recognised by file extension. Declared alphabetically; maps iterate in
/// that order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    C,
    Cpp,
    Csharp,
    Go,
    Java,
    Javascript,
    Kotlin,
    Php,
    Python,
    Ruby,
    Rust,
    Swift,
    Typescript,
}

impl Language {
    pub fn as_str(self) -> &'static str {
        match self {
            Language::C => "c",
            Language::Cpp => "cpp",
            Language::Csharp => "csharp",
            Language::Go => "go",
            Language::Java => "java",
            Language::Javascript => "javascript",
            Language::Kotlin => "kotlin",
            Language::Php => "php",
            Language::Python => "python",
            Language::Ruby => "ruby",
            Language::Rust => "rust",
            Language::Swift => "swift",
            Language::Typescript => "typescript",
        }
    }
}

impl fmt::Display for Language {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// File extension (without the dot) to language.
pub const EXTENSIONS: &[(&str, Language)] = &[
    ("c", Language::C),
    ("h", Language::C),
    ("cc", Language::Cpp),
    ("cpp", Language::Cpp),
    ("cxx", Language::Cpp),
    ("hpp", Language::Cpp),
    ("cs", Language::Csharp),
    ("go", Language::Go),
    ("java", Language::Java),
    ("js", Language::Javascript),
    ("jsx", Language::Javascript),
    ("mjs", Language::Javascript),
    ("cjs", Language::Javascript),
    ("kt", Language::Kotlin),
    ("kts", Language::Kotlin),
    ("php", Language::Php),
    ("py", Language::Python),
    ("rb", Language::Ruby),
    ("rs", Language::Rust),
    ("swift", Language::Swift),
    ("ts", Language::Typescript),
    ("tsx", Language::Typescript),
];

/// The language of a path by its extension, if it is a source file.
pub fn language_of(path: &str) -> Option<Language> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let (_, ext) = name.rsplit_once('.')?;
    EXTENSIONS.iter().find(|(known, _)| *known == ext).map(|(_, language)| *language)
}

/// The build system a manifest file belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestKind {
    Bundler,
    Cargo,
    Cmake,
    Composer,
    Dotnet,
    Go,
    Gradle,
    Maven,
    Npm,
    Python,
    SwiftPackage,
}

/// Build manifest file name to build system.
const MANIFEST_FILES: &[(&str, ManifestKind)] = &[
    ("Cargo.toml", ManifestKind::Cargo),
    ("package.json", ManifestKind::Npm),
    ("go.mod", ManifestKind::Go),
    ("pyproject.toml", ManifestKind::Python),
    ("setup.py", ManifestKind::Python),
    ("pom.xml", ManifestKind::Maven),
    ("build.gradle", ManifestKind::Gradle),
    ("build.gradle.kts", ManifestKind::Gradle),
    ("Gemfile", ManifestKind::Bundler),
    ("composer.json", ManifestKind::Composer),
    ("CMakeLists.txt", ManifestKind::Cmake),
    ("Package.swift", ManifestKind::SwiftPackage),
];

/// Extensions of .NET project files, which have no fixed file name.
const DOTNET_PROJECT_EXTENSIONS: &[&str] = &["csproj", "fsproj", "sln"];

/// Files named like this are entrypoints wherever they sit.
const ENTRYPOINT_ANYWHERE: &[&str] = &["main.go", "main.rs", "__main__.py", "manage.py"];
/// Files named like this are entrypoints only next to a build manifest or in its `src/`; deeper
/// `index.ts` files are barrels, not entrypoints.
const ENTRYPOINT_AT_ROOT: &[&str] = &[
    "index.ts",
    "index.tsx",
    "main.ts",
    "main.tsx",
    "index.js",
    "main.js",
    "index.mjs",
    "main.mjs",
    "main.py",
    "app.py",
];
/// Directory holding extra Rust binaries.
const RUST_BIN_DIR: &str = "src/bin/";

/// Schema files recognised by suffix.
const SCHEMA_SUFFIXES: &[&str] = &[".proto", ".graphql", ".gql", ".schema.json"];
/// Schema files recognised by name prefix and extension.
const OPENAPI_PREFIX: &str = "openapi";
const OPENAPI_EXTENSIONS: &[&str] = &[".yaml", ".yml", ".json"];

/// A build manifest found in the repository.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ManifestFile {
    pub path: String,
    /// Directory holding the manifest; empty at the repository root.
    pub dir: String,
    pub kind: ManifestKind,
}

/// Facts about a set of files: the whole repository, or one curation unit.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct FileFacts {
    pub file_count: usize,
    pub languages: BTreeMap<Language, usize>,
    pub manifests: Vec<ManifestFile>,
    pub entrypoints: Vec<String>,
    pub schema_files: Vec<String>,
}

/// Reads a repo-relative file for the few facts that need content. `None` means the file does
/// not exist or is not UTF-8 text; such a file simply contributes no facts.
pub type ReadFile<'a> = &'a dyn Fn(&str) -> Option<String>;

fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn manifest_kind(path: &str) -> Option<ManifestKind> {
    let name = name_of(path);
    if let Some((_, kind)) = MANIFEST_FILES.iter().find(|(file, _)| *file == name) {
        return Some(*kind);
    }
    let (_, ext) = name.rsplit_once('.')?;
    DOTNET_PROJECT_EXTENSIONS.contains(&ext).then_some(ManifestKind::Dotnet)
}

fn is_schema_file(path: &str) -> bool {
    let name = name_of(path);
    SCHEMA_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
        || (name.starts_with(OPENAPI_PREFIX) && OPENAPI_EXTENSIONS.iter().any(|ext| name.ends_with(ext)))
}

/// Joins `dir` and a `./`-style relative path without `..` segments; `None` when it climbs out.
fn join_relative(dir: &str, relative: &str) -> Option<String> {
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for segment in relative.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

/// Entry files a package.json declares, as repo-relative paths: every `bin` target, `main`,
/// `module` and an `exports` given as a plain string. A malformed file yields none.
fn npm_entry_paths(manifest_dir: &str, text: &str) -> Vec<String> {
    let Ok(serde_json::Value::Object(package)) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let mut raw: Vec<&str> = Vec::new();
    match package.get("bin") {
        Some(serde_json::Value::String(path)) => raw.push(path.as_str()),
        Some(serde_json::Value::Object(map)) => raw.extend(map.values().filter_map(serde_json::Value::as_str)),
        _ => {}
    }
    for field in ["main", "module", "exports"] {
        if let Some(path) = package.get(field).and_then(serde_json::Value::as_str) {
            raw.push(path);
        }
    }
    raw.into_iter().filter_map(|path| join_relative(manifest_dir, path)).collect()
}

fn language_counts(files: &[String]) -> BTreeMap<Language, usize> {
    let mut counts = BTreeMap::new();
    for language in files.iter().filter_map(|f| language_of(f)) {
        *counts.entry(language).or_insert(0) += 1;
    }
    counts
}

impl FileFacts {
    /// Facts whose structure (manifests, entrypoints, schemas) comes from every file of a part of
    /// the repository, while the counts (files, languages) cover only the files the manifest's
    /// include and exclude globs keep. A hidden `main.go` still marks an entrypoint.
    pub fn from_parts(structure: &[String], counted: &[String], read: ReadFile<'_>) -> Self {
        let mut facts = Self::from_files(structure, read);
        facts.file_count = counted.len();
        facts.languages = language_counts(counted);
        facts
    }

    /// Builds the facts of `files` (sorted repo-relative paths). `read` supplies the content of
    /// package.json files for their `bin` entries.
    pub fn from_files(files: &[String], read: ReadFile<'_>) -> Self {
        let mut facts =
            FileFacts { file_count: files.len(), languages: language_counts(files), ..FileFacts::default() };
        for path in files {
            if let Some(kind) = manifest_kind(path) {
                facts.manifests.push(ManifestFile { path: path.clone(), dir: dir_of(path).to_string(), kind });
            }
            if is_schema_file(path) {
                facts.schema_files.push(path.clone());
            }
        }
        facts.manifests.sort();
        facts.schema_files.sort();
        let anchors: BTreeSet<String> = facts
            .manifests
            .iter()
            .flat_map(|m| [m.dir.clone(), join_relative(&m.dir, "src").unwrap_or_default()])
            .collect();
        let present: BTreeSet<&str> = files.iter().map(String::as_str).collect();
        let mut entrypoints = BTreeSet::new();
        for path in files {
            let name = name_of(path);
            let in_rust_bin = path.contains(RUST_BIN_DIR) && name.ends_with(".rs");
            let at_anchor = ENTRYPOINT_AT_ROOT.contains(&name) && anchors.contains(dir_of(path));
            if ENTRYPOINT_ANYWHERE.contains(&name) || in_rust_bin || at_anchor {
                entrypoints.insert(path.clone());
            }
        }
        for manifest in facts.manifests.iter().filter(|m| m.kind == ManifestKind::Npm) {
            let Some(text) = read(&manifest.path) else { continue };
            entrypoints
                .extend(npm_entry_paths(&manifest.dir, &text).into_iter().filter(|p| present.contains(p.as_str())));
        }
        facts.entrypoints = entrypoints.into_iter().collect();
        facts
    }
}

/// What one language's extractor makes of the repository's modules.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LanguageFacts {
    pub modules: usize,
    pub import_edges: usize,
    /// Relative imports that name no file the extractor can find.
    pub unresolved_imports: usize,
    /// Modules the parser flagged with syntax errors.
    pub syntax_errors: usize,
}

/// Facts about the whole repository, the output of `canvas scan`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RepoFacts {
    /// Name of the repository's top-level directory.
    pub name: String,
    /// Package name the root build manifest declares (package.json `name`, go.mod `module`).
    pub package_name: Option<String>,
    pub top_level_dirs: Vec<String>,
    #[serde(flatten)]
    pub files: FileFacts,
    /// One entry per extractable language that has source files, keyed by its extract name
    /// (`typescript`, `go`, `rust`) at the top level of the output.
    #[serde(flatten)]
    pub extracted: BTreeMap<ExtractLanguage, LanguageFacts>,
}

/// The detection languages the extractor can read; any other cannot convert. The error is the
/// language that has no extractor.
impl TryFrom<Language> for ExtractLanguage {
    type Error = Language;

    fn try_from(language: Language) -> Result<Self, Language> {
        match language {
            Language::Typescript => Ok(ExtractLanguage::Typescript),
            Language::Go => Ok(ExtractLanguage::Go),
            Language::Rust => Ok(ExtractLanguage::Rust),
            other => Err(other),
        }
    }
}

/// Name declared by the root package.json or go.mod, without scope or module path.
fn root_package_name(files: &[String], read: ReadFile<'_>) -> Option<String> {
    let has = |name: &str| files.iter().any(|f| f == name);
    if has("package.json") {
        let package: serde_json::Value = serde_json::from_str(&read("package.json")?).ok()?;
        let name = package.get("name")?.as_str()?;
        return name.rsplit('/').next().map(str::to_string).filter(|n| !n.is_empty());
    }
    if has("go.mod") {
        let text = read("go.mod")?;
        let module = text.lines().find_map(|line| line.trim().strip_prefix("module "))?;
        return module.trim().rsplit('/').next().map(str::to_string).filter(|n| !n.is_empty());
    }
    None
}

fn language_facts(
    files: &[String],
    read: ReadFile<'_>,
    reporter: &Reporter,
) -> Result<BTreeMap<ExtractLanguage, LanguageFacts>, Error> {
    let registry = Registry::standard();
    let specs = registry.specs();
    let mut snapshot = Snapshot::new();
    for path in files.iter().filter(|p| specs.iter().any(|s| s.reads_source(p) || s.is_manifest(p))) {
        if let Some(text) = read(path) {
            snapshot.insert(path.clone(), normalize_source(&text));
        }
    }
    let mut facts = BTreeMap::new();
    for (language, extracted) in registry.extract_each(&snapshot)? {
        for warning in &extracted.warnings {
            reporter.warn(&warning.to_string());
        }
        let extraction = extracted.extraction;
        facts.insert(
            language,
            LanguageFacts {
                modules: extraction.modules.len(),
                import_edges: extraction.imports.len(),
                unresolved_imports: extraction.unresolved.len(),
                syntax_errors: extraction.syntax_errors.len(),
            },
        );
    }
    Ok(facts)
}

impl RepoFacts {
    /// `name` is the repository directory's name; `files` the sorted working-tree listing.
    pub fn from_files(name: &str, files: &[String], read: ReadFile<'_>, reporter: &Reporter) -> Result<Self, Error> {
        let top_level_dirs: BTreeSet<&str> =
            files.iter().filter_map(|f| f.split_once('/').map(|(top, _)| top)).collect();
        Ok(Self {
            name: name.to_string(),
            package_name: root_package_name(files, read),
            top_level_dirs: top_level_dirs.into_iter().map(str::to_string).collect(),
            files: FileFacts::from_files(files, read),
            extracted: language_facts(files, read, reporter)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_extract_language_conversion_table() {
        let cases = [
            (Language::Typescript, Some(ExtractLanguage::Typescript)),
            (Language::Go, Some(ExtractLanguage::Go)),
            (Language::Rust, Some(ExtractLanguage::Rust)),
            (Language::Python, None),
            (Language::C, None),
        ];
        for (language, want) in cases {
            assert_eq!(ExtractLanguage::try_from(language).ok(), want, "{language}");
        }
    }

    #[test]
    fn test_repo_facts_serialize_extracted_languages_at_top_level() {
        let mut extracted = BTreeMap::new();
        extracted.insert(ExtractLanguage::Typescript, LanguageFacts { modules: 2, ..LanguageFacts::default() });
        let facts = RepoFacts {
            name: "r".into(),
            package_name: None,
            top_level_dirs: Vec::new(),
            files: FileFacts::default(),
            extracted,
        };
        let json = serde_json::to_value(&facts).unwrap();
        assert_eq!(json["typescript"]["modules"], 2);
        assert!(json.get("go").is_none());
    }

    #[test]
    fn test_language_of_table() {
        let cases = [
            ("src/main.rs", Some(Language::Rust)),
            ("a/b.tsx", Some(Language::Typescript)),
            ("x.d.ts", Some(Language::Typescript)),
            ("README.md", None),
            ("Makefile", None),
            (".gitignore", None),
            ("dir.ts/file", None),
        ];
        for (path, want) in cases {
            assert_eq!(language_of(path), want, "{path}");
        }
    }

    #[test]
    fn test_entrypoints_table() {
        let cases: [(&str, &[&str], &[&str]); 5] = [
            (
                "rust bins",
                &["Cargo.toml", "src/main.rs", "src/bin/tool.rs", "src/lib.rs"],
                &["src/bin/tool.rs", "src/main.rs"],
            ),
            (
                "go cmd",
                &["go.mod", "cmd/api/main.go", "cmd/worker/main.go", "internal/x.go"],
                &["cmd/api/main.go", "cmd/worker/main.go"],
            ),
            (
                "ts index next to manifest or in src",
                &["package.json", "index.ts", "src/main.ts", "src/deep/index.ts"],
                &["index.ts", "src/main.ts"],
            ),
            ("ts barrel without a manifest is not an entrypoint", &["lib/index.ts"], &[]),
            ("python", &["pyproject.toml", "src/app/__main__.py", "manage.py"], &["manage.py", "src/app/__main__.py"]),
        ];
        for (name, input, want) in cases {
            let facts = FileFacts::from_files(&files(input), &|_| None);
            assert_eq!(facts.entrypoints, want, "{name}");
        }
    }

    #[test]
    fn test_npm_entry_paths_table() {
        let cases = [
            ("bin string", r#"{"bin": "./cli.js"}"#, vec!["pkg/cli.js"]),
            ("bin map", r#"{"bin": {"a": "bin/a.js", "b": "bin/b.js"}}"#, vec!["pkg/bin/a.js", "pkg/bin/b.js"]),
            ("main", r#"{"main": "dist/index.js"}"#, vec!["pkg/dist/index.js"]),
            ("module", r#"{"module": "./esm/index.js"}"#, vec!["pkg/esm/index.js"]),
            ("exports string", r#"{"exports": "./src/index.ts"}"#, vec!["pkg/src/index.ts"]),
            ("exports map is not read", r#"{"exports": {".": "./a.js"}}"#, vec![]),
            (
                "all together",
                r#"{"bin": "b.js", "main": "m.js", "module": "e.js"}"#,
                vec!["pkg/b.js", "pkg/m.js", "pkg/e.js"],
            ),
            ("climbing out", r#"{"bin": "../../x.js", "main": "../../y.js"}"#, vec![]),
            ("non-string main", r#"{"main": 3}"#, vec![]),
            ("none", r#"{"name": "x"}"#, vec![]),
            ("malformed", "not json", vec![]),
        ];
        for (name, text, want) in cases {
            assert_eq!(npm_entry_paths("pkg", text), want, "{name}");
        }
    }

    #[test]
    fn test_declared_entry_must_exist_in_listing() {
        let listing = files(&["package.json", "cli.js"]);
        let read = |_: &str| Some(r#"{"bin": {"a": "cli.js", "b": "dist/b.js"}, "main": "dist/main.js"}"#.to_string());
        let facts = FileFacts::from_files(&listing, &read);
        assert_eq!(facts.entrypoints, ["cli.js"]);
    }

    #[test]
    fn test_schema_files_table() {
        let listing = files(&[
            "a.proto",
            "api/openapi.yaml",
            "openapi-v2.json",
            "x/thing.schema.json",
            "q.graphql",
            "other.json",
            "openapi.md",
        ]);
        let facts = FileFacts::from_files(&listing, &|_| None);
        assert_eq!(
            facts.schema_files,
            ["a.proto", "api/openapi.yaml", "openapi-v2.json", "q.graphql", "x/thing.schema.json"]
        );
    }

    #[test]
    fn test_root_package_name_table() {
        let listing = files(&["package.json"]);
        let npm = |_: &str| Some(r#"{"name": "@acme/widget"}"#.to_string());
        assert_eq!(root_package_name(&listing, &npm).as_deref(), Some("widget"));
        let go_listing = files(&["go.mod"]);
        let go = |_: &str| Some("module github.com/acme/svc\n\ngo 1.22\n".to_string());
        assert_eq!(root_package_name(&go_listing, &go).as_deref(), Some("svc"));
        assert_eq!(root_package_name(&files(&["README.md"]), &|_| None), None);
    }
}
