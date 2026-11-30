//! The import engine: rules over the source files of the project instead of the model. It reads
//! TypeScript files (`.ts`, `.tsx`; `node_modules` skipped) from a source root and checks which
//! imports and string literals appear where. Globs use `globset` syntax, where `*` also crosses
//! `/`, so `@nestjs/*` covers `@nestjs/core/testing` and `src/domain/**` covers every file below it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use cel_core::{Conventions, EngineId, Id, Model, Ref, RuleDef, RuleName, RuleSpec};
use cel_extract::{ImportEdge, Language, Registry, SourceScan, read_snapshot, scan_typescript};
use globset::{Glob, GlobSet, GlobSetBuilder};

use crate::engine::{Hit, RuleEngine};
use crate::error::Error;

/// The id rule files use to select this engine.
pub const IMPORTS_ENGINE: &str = "imports";

pub struct ImportEngine {
    id: EngineId,
    /// `None` when no source tree is at hand (merging layers in a store): rules then report
    /// nothing instead of failing, and `cel check --rules` is where they are enforced.
    root: Option<PathBuf>,
}

impl ImportEngine {
    /// An engine with no source tree; every rule yields no hits.
    pub fn detached() -> Result<Self, Error> {
        Ok(Self { id: EngineId::new(IMPORTS_ENGINE).map_err(Error::InvalidBuiltinName)?, root: None })
    }

    /// An engine reading the source files under `root`.
    pub fn at(root: PathBuf) -> Result<Self, Error> {
        Ok(Self { root: Some(root), ..Self::detached()? })
    }
}

impl RuleEngine for ImportEngine {
    fn id(&self) -> &EngineId {
        &self.id
    }

    fn run(&self, model: &Model, _: &Conventions, rules: &[&RuleDef]) -> Result<Vec<Hit>, Error> {
        let Some(root) = &self.root else {
            return Ok(Vec::new());
        };
        let tree = SourceTree::read(root)?;
        let owners = file_owners(model);
        let mut hits = Vec::new();
        for rule in rules {
            let mut flag = |file: &str, detail: String| {
                let element = owners.get(file).map(|id| Ref::Node((*id).clone()));
                hits.push(Hit { rule: rule.name().clone(), element, detail: Some(detail) });
            };
            match rule.spec() {
                RuleSpec::ForbidImports { paths, specifiers } => {
                    let (paths, specifiers) = (globs(rule.name(), paths)?, globs(rule.name(), specifiers)?);
                    forbid_imports(&tree, &paths, &specifiers, &mut flag);
                }
                RuleSpec::ForbidCrossImports { from, into } => {
                    let (from, into) = (globs(rule.name(), from)?, globs(rule.name(), into)?);
                    forbid_cross_imports(&tree, &from, &into, &mut flag);
                }
                RuleSpec::ForbidStringLiterals { patterns, allowed_in } => {
                    let (patterns, allowed_in) = (globs(rule.name(), patterns)?, globs(rule.name(), allowed_in)?);
                    forbid_string_literals(&tree, &patterns, &allowed_in, &mut flag);
                }
                _ => return Err(Error::UnsupportedSpec { engine: self.id.clone(), rule: rule.name().clone() }),
            }
            for (path, reason) in &tree.unreadable {
                flag(path, format!("could not be read, so its imports are unchecked: {reason}"));
            }
        }
        Ok(hits)
    }
}

/// The TypeScript files under a source root, with what the rules need from each.
struct SourceTree {
    scans: BTreeMap<String, SourceScan>,
    /// Imports of project files that resolved to another project file.
    edges: Vec<ImportEdge>,
    unreadable: Vec<(String, String)>,
}

impl SourceTree {
    fn read(root: &Path) -> Result<Self, Error> {
        let source_error = |reason: String| Error::SourceRead { root: root.display().to_string(), reason };
        let registry = Registry::standard();
        let spec = registry.spec(Language::Typescript).map_err(|e| source_error(e.to_string()))?;
        let read = read_snapshot(root, &[spec]).map_err(|e| source_error(e.to_string()))?;
        let mut scans = BTreeMap::new();
        for (path, text) in &read.snapshot {
            if spec.reads_source(path) {
                scans.insert(path.clone(), scan_typescript(path, text).map_err(|e| source_error(e.to_string()))?);
            }
        }
        let extracted = registry.extract_each(&read.snapshot).map_err(|e| source_error(e.to_string()))?;
        let edges = extracted.into_values().flat_map(|e| e.extraction.imports).collect();
        let unreadable = read.skipped.into_iter().map(|s| (s.path, s.reason)).collect();
        Ok(Self { scans, edges, unreadable })
    }
}

/// The first node (by id) that has a code ref into each file, so a violation lands on the model
/// element that describes the file when there is one.
fn file_owners(model: &Model) -> BTreeMap<&str, &Id> {
    let mut owners = BTreeMap::new();
    for node in model.nodes.values() {
        for code_ref in &node.code_refs {
            owners.entry(code_ref.path.as_str()).or_insert(&node.id);
        }
    }
    owners
}

fn globs(rule: &RuleName, patterns: &[String]) -> Result<GlobSet, Error> {
    let bad = |glob: &str, reason: String| Error::BadGlob { rule: rule.clone(), glob: glob.to_owned(), reason };
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(Glob::new(pattern).map_err(|e| bad(pattern, e.to_string()))?);
    }
    builder.build().map_err(|e| bad(&patterns.join(", "), e.to_string()))
}

type Flag<'a> = dyn FnMut(&str, String) + 'a;

fn forbid_imports(tree: &SourceTree, paths: &GlobSet, specifiers: &GlobSet, flag: &mut Flag<'_>) {
    for (path, scan) in tree.scans.iter().filter(|(path, _)| paths.is_match(path.as_str())) {
        for import in scan.imports.iter().filter(|i| specifiers.is_match(i.text.as_str())) {
            flag(path, format!("{path}:{} imports \"{}\"", import.line, import.text));
        }
    }
}

fn forbid_cross_imports(tree: &SourceTree, from: &GlobSet, into: &GlobSet, flag: &mut Flag<'_>) {
    for edge in tree.edges.iter().filter(|e| from.is_match(e.from.as_str()) && into.is_match(e.to.as_str())) {
        flag(&edge.from, format!("{} imports {}", edge.from, edge.to));
    }
}

fn forbid_string_literals(tree: &SourceTree, patterns: &GlobSet, allowed_in: &GlobSet, flag: &mut Flag<'_>) {
    for (path, scan) in tree.scans.iter().filter(|(path, _)| !allowed_in.is_match(path.as_str())) {
        for literal in scan.strings.iter().filter(|s| patterns.is_match(s.text.as_str())) {
            flag(path, format!("{path}:{} has the string literal \"{}\"", literal.line, literal.text));
        }
    }
}
