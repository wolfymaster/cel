//! The registry of languages the extractor reads: TypeScript, Go and Rust. Each `LanguageSpec` declares
//! its source files, manifests and skipped directories as data and builds its extractor from the
//! files it reads; `Registry` runs every language that has sources and merges the results. The
//! rules of each language (what a module is, which names are symbols) are in `docs/canvas-format.md`.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::extraction::{Extraction, Extractor, Snapshot};
use crate::go::{GO_EXTENSIONS, GO_MOD, GoExtractor, TEST_SUFFIX};
use crate::hashing::HASH_SCHEME;
use crate::resolve::ResolveConfig;
use crate::rust::{CARGO_TOML, RustExtractor};
use crate::treesitter::{TYPESCRIPT_EXTENSIONS, TypeScriptExtractor};

/// Directory every language skips: git internals.
pub(crate) const GIT_DIR: &str = ".git";

const TSCONFIG: &str = "tsconfig.json";

/// A language the extractor can read. The string form is the persisted and wire name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    Typescript,
    Go,
    Rust,
}

impl Language {
    pub fn as_str(self) -> &'static str {
        match self {
            Language::Typescript => "typescript",
            Language::Go => "go",
            Language::Rust => "rust",
        }
    }
}

impl fmt::Display for Language {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Language {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Error> {
        [Language::Typescript, Language::Go, Language::Rust]
            .into_iter()
            .find(|language| language.as_str() == text)
            .ok_or_else(|| Error::UnknownLanguage(text.to_string()))
    }
}

/// Where a manifest file may sit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManifestScope {
    /// Only at the repository root.
    Root,
    /// At any depth: nested packages, crates and workspaces each carry their own.
    Anywhere,
}

/// A configuration file a language's extractor needs, by file name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManifestName {
    pub file_name: &'static str,
    pub scope: ManifestScope,
}

impl ManifestName {
    fn matches(&self, path: &str) -> bool {
        match self.scope {
            ManifestScope::Root => path == self.file_name,
            ManifestScope::Anywhere => path.rsplit('/').next() == Some(self.file_name),
        }
    }
}

/// A manifest the extractor could not use and went on without. Reported to the operator, never
/// dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigWarning {
    pub manifest: String,
    pub reason: String,
}

impl fmt::Display for ConfigWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ignoring {} for import resolution: {}", self.manifest, self.reason)
    }
}

/// An extractor built from a snapshot's manifests, with the manifests it had to ignore.
pub struct Configured {
    pub extractor: Box<dyn Extractor>,
    pub warnings: Vec<ConfigWarning>,
}

/// Everything the registry knows about one language, as data. To add a language: write its
/// extractor, declare a `LanguageSpec` and add it to `Registry::standard`.
#[derive(Clone, Copy)]
pub struct LanguageSpec {
    pub language: Language,
    /// Suffixes (with the dot) of the source files the extractor reads.
    pub source_extensions: &'static [&'static str],
    /// Source files that are read but never listed as modules (TypeScript declaration files).
    pub non_module_suffixes: &'static [&'static str],
    pub manifests: &'static [ManifestName],
    /// Directory names never walked for this language, besides `.git`.
    pub skipped_dirs: &'static [&'static str],
    /// Builds the extractor from the language's slice of the snapshot (sources and manifests).
    /// A manifest that cannot be used becomes a warning; only a failure of the extractor itself
    /// is an error.
    pub configure: fn(&Snapshot) -> Result<Configured, Error>,
}

impl LanguageSpec {
    pub fn reads_source(&self, path: &str) -> bool {
        self.source_extensions.iter().any(|ext| path.ends_with(ext))
    }

    pub fn is_manifest(&self, path: &str) -> bool {
        self.manifests.iter().any(|m| m.matches(path))
    }

    /// Whether the extractor lists `path` as a module: a source file that is not a declaration-only one.
    pub fn lists_module(&self, path: &str) -> bool {
        self.reads_source(path) && !self.non_module_suffixes.iter().any(|suffix| path.ends_with(suffix))
    }

    /// The part of `snapshot` this language reads: its sources and its manifests.
    pub fn slice(&self, snapshot: &Snapshot) -> Snapshot {
        snapshot
            .iter()
            .filter(|(path, _)| self.reads_source(path) || self.is_manifest(path))
            .map(|(path, text)| (path.clone(), text.clone()))
            .collect()
    }
}

fn configure_typescript(snapshot: &Snapshot) -> Result<Configured, Error> {
    let mut warnings = Vec::new();
    let config = match snapshot.get(TSCONFIG) {
        Some(text) => ResolveConfig::from_tsconfig(TSCONFIG, text, "").unwrap_or_else(|e| {
            warnings.push(ConfigWarning { manifest: TSCONFIG.to_string(), reason: e.to_string() });
            ResolveConfig::default()
        }),
        None => ResolveConfig::default(),
    };
    Ok(Configured { extractor: Box::new(TypeScriptExtractor::new(config)), warnings })
}

fn configure_go(snapshot: &Snapshot) -> Result<Configured, Error> {
    let (extractor, warnings) = GoExtractor::from_snapshot(snapshot);
    Ok(Configured { extractor: Box::new(extractor), warnings })
}

const GO: LanguageSpec = LanguageSpec {
    language: Language::Go,
    source_extensions: &GO_EXTENSIONS,
    non_module_suffixes: &[TEST_SUFFIX],
    manifests: &[ManifestName { file_name: GO_MOD, scope: ManifestScope::Anywhere }],
    // `vendor` and `testdata` are not listed: the extractor reports their files as skipped, so both
    // snapshot sources (disk and git tree) behave alike.
    skipped_dirs: &[],
    configure: configure_go,
};

fn configure_rust(snapshot: &Snapshot) -> Result<Configured, Error> {
    let (extractor, warnings) = RustExtractor::from_manifests(snapshot);
    Ok(Configured { extractor: Box::new(extractor), warnings })
}

const RUST: LanguageSpec = LanguageSpec {
    language: Language::Rust,
    source_extensions: &[".rs"],
    non_module_suffixes: &[],
    manifests: &[ManifestName { file_name: CARGO_TOML, scope: ManifestScope::Anywhere }],
    // Cargo's `target` directory is skipped by the extractor itself, only where it sits beside a
    // `Cargo.toml`: a module directory named `target` is ordinary source.
    skipped_dirs: &[],
    configure: configure_rust,
};

const TYPESCRIPT: LanguageSpec = LanguageSpec {
    language: Language::Typescript,
    source_extensions: &TYPESCRIPT_EXTENSIONS,
    non_module_suffixes: &[".d.ts"],
    manifests: &[ManifestName { file_name: TSCONFIG, scope: ManifestScope::Root }],
    skipped_dirs: &["node_modules"],
    configure: configure_typescript,
};

/// One language's extraction with the manifests it ignored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Extracted {
    pub extraction: Extraction,
    pub warnings: Vec<ConfigWarning>,
}

/// The languages the extractor can read, keyed by `Language`.
pub struct Registry {
    specs: BTreeMap<Language, LanguageSpec>,
}

impl Registry {
    /// A registry with no languages; fill it with `register`.
    pub fn empty() -> Self {
        Self { specs: BTreeMap::new() }
    }

    /// Every language this build can extract.
    pub fn standard() -> Self {
        Self { specs: BTreeMap::from([(TYPESCRIPT.language, TYPESCRIPT), (GO.language, GO), (RUST.language, RUST)]) }
    }

    /// Adds a language; registering one twice is an error.
    pub fn register(&mut self, spec: LanguageSpec) -> Result<(), Error> {
        if self.specs.contains_key(&spec.language) {
            return Err(Error::DuplicateLanguage(spec.language));
        }
        self.specs.insert(spec.language, spec);
        Ok(())
    }

    /// The spec of a registered language; an unregistered one is an error.
    pub fn spec(&self, language: Language) -> Result<&LanguageSpec, Error> {
        self.specs.get(&language).ok_or(Error::LanguageNotRegistered(language))
    }

    /// Every registered spec, in `Language` order.
    pub fn specs(&self) -> Vec<&LanguageSpec> {
        self.specs.values().collect()
    }

    /// The registered language whose source files include `path`, if any.
    pub fn spec_for_source(&self, path: &str) -> Option<&LanguageSpec> {
        self.specs.values().find(|spec| spec.reads_source(path))
    }

    /// The registered language that lists `path` as a module, if any.
    pub fn spec_for_module(&self, path: &str) -> Option<&LanguageSpec> {
        self.specs.values().find(|spec| spec.lists_module(path))
    }

    /// Extracts each registered language that has source files in `snapshot`, from its own slice.
    pub fn extract_each(&self, snapshot: &Snapshot) -> Result<BTreeMap<Language, Extracted>, Error> {
        let mut out = BTreeMap::new();
        for spec in self.specs.values() {
            let slice = spec.slice(snapshot);
            if !slice.keys().any(|path| spec.reads_source(path)) {
                continue;
            }
            let Configured { extractor, warnings } = (spec.configure)(&slice)?;
            out.insert(spec.language, Extracted { extraction: extractor.extract(&slice)?, warnings });
        }
        Ok(out)
    }

    /// Extracts every registered language and merges the results into one extraction. A module
    /// path produced by two languages is an error.
    pub fn extract(&self, snapshot: &Snapshot) -> Result<Extracted, Error> {
        let mut parts = Vec::new();
        let mut warnings = Vec::new();
        for extracted in self.extract_each(snapshot)?.into_values() {
            parts.push(extracted.extraction);
            warnings.extend(extracted.warnings);
        }
        Ok(Extracted { extraction: merge(parts)?, warnings })
    }
}

/// Concatenates per-language extractions into one with the same sorted-list guarantees.
fn merge(parts: Vec<Extraction>) -> Result<Extraction, Error> {
    let mut out = Extraction::default();
    for part in parts {
        if part.hash_scheme != HASH_SCHEME {
            return Err(Error::HashSchemeMismatch { prev: HASH_SCHEME, next: part.hash_scheme });
        }
        out.modules.extend(part.modules);
        out.symbols.extend(part.symbols);
        out.imports.extend(part.imports);
        out.unresolved.extend(part.unresolved);
        out.syntax_errors.extend(part.syntax_errors);
        out.skipped.extend(part.skipped);
        out.duplicates.extend(part.duplicates);
        for (file, module) in part.sources {
            if out.sources.insert(file.clone(), module).is_some() {
                return Err(Error::ModuleCollision(file));
            }
        }
    }
    out.modules.sort();
    if let Some(pair) = out.modules.windows(2).find(|w| w[0] == w[1]) {
        return Err(Error::ModuleCollision(pair[0].clone()));
    }
    out.symbols.sort_by(|a, b| (&a.module, &a.name).cmp(&(&b.module, &b.name)));
    out.imports.sort();
    out.unresolved.sort_by(|a, b| a.from.cmp(&b.from));
    out.syntax_errors.sort();
    out.skipped.sort_by(|a, b| a.path.cmp(&b.path));
    out.duplicates.sort_by(|a, b| (&a.module, &a.name, &a.dropped_file).cmp(&(&b.module, &b.name, &b.dropped_file)));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(files: &[(&str, &str)]) -> Snapshot {
        files.iter().map(|(p, t)| (p.to_string(), t.to_string())).collect()
    }

    #[test]
    fn test_language_string_round_trip() {
        for (text, language) in [("typescript", Language::Typescript), ("go", Language::Go), ("rust", Language::Rust)] {
            assert_eq!(text.parse::<Language>().unwrap(), language);
            assert_eq!(language.to_string(), text);
            assert_eq!(serde_json::to_string(&language).unwrap(), format!("\"{text}\""));
        }
        for bad in ["", "TypeScript", "python", "ts"] {
            assert!(matches!(bad.parse::<Language>(), Err(Error::UnknownLanguage(_))), "{bad:?}");
        }
    }

    #[test]
    fn test_registry_lookup_fails_loudly() {
        let registry = Registry::standard();
        assert_eq!(registry.spec(Language::Typescript).unwrap().language, Language::Typescript);
        assert_eq!(registry.spec(Language::Go).unwrap().language, Language::Go);
        assert!(matches!(Registry::empty().spec(Language::Go), Err(Error::LanguageNotRegistered(Language::Go))));
    }

    #[test]
    fn test_registry_duplicate_registration_is_an_error() {
        let mut registry = Registry::empty();
        registry.register(TYPESCRIPT).unwrap();
        assert!(matches!(registry.register(TYPESCRIPT), Err(Error::DuplicateLanguage(Language::Typescript))));
    }

    #[test]
    fn test_spec_path_queries_table() {
        let registry = Registry::standard();
        let cases = [
            ("src/a.ts", true, true),
            ("src/a.tsx", true, true),
            ("src/a.d.ts", true, false),
            ("src/a.js", false, false),
            ("README.md", false, false),
        ];
        for (path, source, module) in cases {
            assert_eq!(registry.spec_for_source(path).is_some(), source, "{path}");
            assert_eq!(registry.spec_for_module(path).is_some(), module, "{path}");
        }
    }

    #[test]
    fn test_manifest_scope_table() {
        let root = ManifestName { file_name: "tsconfig.json", scope: ManifestScope::Root };
        let any = ManifestName { file_name: "go.mod", scope: ManifestScope::Anywhere };
        for (name, path, want) in [
            (root, "tsconfig.json", true),
            (root, "pkg/tsconfig.json", false),
            (any, "go.mod", true),
            (any, "a/b/go.mod", true),
            (any, "a/ago.mod", false),
        ] {
            assert_eq!(name.matches(path), want, "{path}");
        }
    }

    #[test]
    fn test_extract_reports_a_bad_tsconfig_as_a_warning() {
        let snap = snapshot(&[("a.ts", "export const x = 1;"), ("tsconfig.json", "{nope")]);
        let got = Registry::standard().extract(&snap).unwrap();
        assert_eq!(got.extraction.modules, ["a.ts"]);
        assert_eq!(got.warnings.len(), 1);
        assert!(got.warnings[0].to_string().starts_with("ignoring tsconfig.json for import resolution: "));
    }

    #[test]
    fn test_extract_skips_languages_without_sources() {
        let snap = snapshot(&[("tsconfig.json", "{nope"), ("notes.md", "x")]);
        let each = Registry::standard().extract_each(&snap).unwrap();
        assert!(each.is_empty());
    }

    #[test]
    fn test_merge_collisions_are_errors() {
        let module = Extraction { modules: vec!["m".into()], ..Extraction::default() };
        let source = Extraction { sources: BTreeMap::from([("f.go".into(), "pkg".into())]), ..Extraction::default() };
        assert!(matches!(merge(vec![module.clone(), module]), Err(Error::ModuleCollision(m)) if m == "m"));
        assert!(matches!(merge(vec![source.clone(), source]), Err(Error::ModuleCollision(m)) if m == "f.go"));
    }

    #[test]
    fn test_merge_sorts_and_keeps_sources() {
        let a = Extraction { modules: vec!["b.ts".into()], ..Extraction::default() };
        let b = Extraction {
            modules: vec!["a".into()],
            sources: BTreeMap::from([("a/x.go".into(), "a".into())]),
            ..Extraction::default()
        };
        let merged = merge(vec![a, b]).unwrap();
        assert_eq!(merged.modules, ["a", "b.ts"]);
        assert_eq!(merged.sources["a/x.go"], "a");
    }
}
