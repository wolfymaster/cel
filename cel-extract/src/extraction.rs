use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::hashing::HASH_SCHEME;
use crate::hunks::LineRange;
use crate::resolve::UnresolvedReason;

/// Repo-relative path (forward slashes) to file text.
pub type Snapshot = BTreeMap<String, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Class,
    Variable,
    TypeAlias,
    Interface,
    Enum,
    Namespace,
    Struct,
    Trait,
    Method,
    Const,
    Static,
    Module,
    Macro,
    /// `export default <expression>` that is not a named declaration.
    DefaultValue,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Symbol {
    pub module: String,
    pub name: String,
    pub kind: SymbolKind,
    /// The source file defining the symbol when it is not `module` itself: a package-level module
    /// (a Go package directory) spans several files. `None` when it equals `module`, which is
    /// always the case where a module is one file. Never part of an element key or a hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// XXH3-64 (see `HASH_SCHEME`) of the declaration text, whitespace collapsed and its own name masked, so a pure
    /// rename keeps the hash while any signature or body edit changes it.
    pub body_hash: u64,
    /// Lookup alias for a default export: the identifier it declares or re-exports
    /// (`export default class Foo`, `export default Foo;`); `None` for anonymous defaults and for
    /// every named export. `name` is the exported name (`default`) and the only name that keys ids
    /// and feeds hashing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_name: Option<String>,
    /// The lines the declaration spans in its defining file, 1-based and inclusive. Never part
    /// of an element key or a hash, so moving code does not change what the symbol is. `None`
    /// for values built without positions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<LineRange>,
}

impl Symbol {
    /// Whether a code reference to `name` points at this symbol: its exported name, or the local
    /// identifier of a default export.
    pub fn answers_to(&self, name: &str) -> bool {
        self.name == name || self.local_name.as_deref() == Some(name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ImportEdge {
    pub from: String,
    pub to: String,
}

/// An import that names a project file but could not be matched to one. Reported, never dropped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnresolvedImport {
    pub from: String,
    pub specifier: String,
    pub reason: UnresolvedReason,
}

/// Why a path was left out of an extraction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// `#` separates module and symbol in persisted keys, so a path holding one is ambiguous.
    ReservedCharacter,
    /// A Go `_test.go` file: test code is not part of the package a dependent imports.
    TestFile,
    /// A Go file whose header carries the `// Code generated ... DO NOT EDIT.` marker.
    Generated,
    /// A Go file whose `package` clause differs from the directory's most common one.
    MixedPackage,
    /// A Go file without a package clause (empty, or the clause lost to a syntax error): it names no package.
    NoPackageClause,
    /// A Go file under a `vendor` directory: a copy of a third-party package.
    Vendored,
    /// A Go file the Go tool ignores: under a `testdata` directory, or in a directory or with a name starting
    /// with `_` or `.`.
    IgnoredByGoTool,
    /// A Rust build script (`build.rs` or the `package.build` path): it generates code at build time,
    /// so its output is not visible to extraction.
    BuildScript,
    /// A Rust file under the `target` directory beside a `Cargo.toml`: Cargo's build output, not source.
    CargoTarget,
    /// A Rust source file that no crate root reaches through `mod` declarations, so it has no module path.
    NotInModuleTree,
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SkipReason::ReservedCharacter => "its path contains '#'",
            SkipReason::TestFile => "a Go test file",
            SkipReason::Generated => "generated code",
            SkipReason::MixedPackage => "its package differs from the directory's",
            SkipReason::NoPackageClause => "it has no package clause",
            SkipReason::Vendored => "vendored third-party code",
            SkipReason::IgnoredByGoTool => "the Go tool ignores it",
            SkipReason::BuildScript => "a Rust build script",
            SkipReason::CargoTarget => "Cargo build output",
            SkipReason::NotInModuleTree => "no crate root reaches it through `mod` declarations",
        })
    }
}

/// A declaration dropped because another file of the same module declares the name first. Go
/// files of one package may collide when build constraints select between them; the extractor
/// keeps the first file in path order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateSymbol {
    pub module: String,
    pub name: String,
    pub kept_file: String,
    pub dropped_file: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedPath {
    pub path: String,
    pub reason: SkipReason,
}

/// The facts one snapshot yields. Lists are sorted, so equal code gives equal extractions.
/// `.d.ts` files are not modules; imports that land on one are reported as unresolved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extraction {
    /// The `HASH_SCHEME` the body hashes were made with.
    pub hash_scheme: u32,
    pub modules: Vec<String>,
    pub symbols: Vec<Symbol>,
    pub imports: Vec<ImportEdge>,
    pub unresolved: Vec<UnresolvedImport>,
    /// Modules the parser flagged with syntax errors; their facts are best effort.
    pub syntax_errors: Vec<String>,
    pub skipped: Vec<SkippedPath>,
    /// Declarations dropped because a name was declared twice in one module.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub duplicates: Vec<DuplicateSymbol>,
    /// Source file path to the module that owns it, for every file that is not itself a module
    /// (the files of a package-level module). Empty when every module is one file. A code ref
    /// naming a key here resolves as the owning module.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sources: BTreeMap<String, String>,
}

impl Default for Extraction {
    fn default() -> Self {
        Self {
            hash_scheme: HASH_SCHEME,
            modules: Vec::new(),
            symbols: Vec::new(),
            imports: Vec::new(),
            unresolved: Vec::new(),
            syntax_errors: Vec::new(),
            skipped: Vec::new(),
            duplicates: Vec::new(),
            sources: BTreeMap::new(),
        }
    }
}

/// Turns a snapshot into an `Extraction` for one language. Contract: reads only the snapshot (the
/// source files and manifests its `LanguageSpec` declares; other files are ignored), lists every
/// module of its language, tolerates syntax errors by reporting them, and returns the same output
/// for the same input. Configuration (import resolution settings) is fixed at construction.
pub trait Extractor {
    fn extract(&self, snapshot: &Snapshot) -> Result<Extraction, Error>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extraction_persisted_before_package_modules_still_deserializes() {
        let json = r#"{
            "hash_scheme": 1,
            "modules": ["a.ts"],
            "symbols": [
                {"module": "a.ts", "name": "f", "kind": "function", "body_hash": 42},
                {"module": "a.ts", "name": "default", "kind": "default_value", "body_hash": 7, "local_name": "Foo"}
            ],
            "imports": [{"from": "a.ts", "to": "b.ts"}],
            "unresolved": [],
            "syntax_errors": [],
            "skipped": []
        }"#;
        let got: Extraction = serde_json::from_str(json).unwrap();
        let want = Extraction {
            modules: vec!["a.ts".into()],
            symbols: vec![
                Symbol {
                    module: "a.ts".into(),
                    name: "f".into(),
                    kind: SymbolKind::Function,
                    file: None,
                    body_hash: 42,
                    lines: None,
                    local_name: None,
                },
                Symbol {
                    module: "a.ts".into(),
                    name: "default".into(),
                    kind: SymbolKind::DefaultValue,
                    file: None,
                    body_hash: 7,
                    lines: None,
                    local_name: Some("Foo".into()),
                },
            ],
            imports: vec![ImportEdge { from: "a.ts".into(), to: "b.ts".into() }],
            ..Extraction::default()
        };
        assert_eq!(got, want);
        let again: serde_json::Value = serde_json::from_str(&serde_json::to_string(&got).unwrap()).unwrap();
        assert_eq!(again, serde_json::from_str::<serde_json::Value>(json).unwrap());
    }

    #[test]
    fn test_symbol_kinds_use_snake_case_names() {
        for (kind, name) in [
            (SymbolKind::TypeAlias, "type_alias"),
            (SymbolKind::DefaultValue, "default_value"),
            (SymbolKind::Struct, "struct"),
            (SymbolKind::Static, "static"),
        ] {
            assert_eq!(serde_json::to_string(&kind).unwrap(), format!("\"{name}\""));
        }
    }
}
