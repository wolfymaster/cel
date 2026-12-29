//! The import engine: rules over the source files of the project instead of the model. It reads
//! TypeScript files (`.ts`, `.tsx`; `node_modules` skipped) from a source root and checks which
//! imports and string literals appear where. Globs use `globset` syntax, where `*` also crosses
//! `/`, so `@nestjs/*` covers `@nestjs/core/testing` and `src/domain/**` covers every file below it.
//! In a project that lists codebases each is checked on its own, with paths that start at it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use cel_core::{CodeScope, Conventions, EngineId, Id, Model, Ref, RuleDef, RuleName, RuleSpec};
use cel_extract::{
    ImportEdge, Language, LanguageSpec, Registry, Snapshot, SnapshotRead, SourceScan, read_snapshot, scan_typescript,
};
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
    /// The code under `root` that rules read.
    scopes: Vec<CodeScope>,
}

impl ImportEngine {
    /// An engine with no source tree; every rule yields no hits.
    pub fn detached() -> Result<Self, Error> {
        Ok(Self {
            id: EngineId::new(IMPORTS_ENGINE).map_err(Error::InvalidBuiltinName)?,
            root: None,
            scopes: Vec::new(),
        })
    }

    /// An engine reading the source files of `scopes` in the repository at `root`.
    pub fn at(root: PathBuf, scopes: Vec<CodeScope>) -> Result<Self, Error> {
        Ok(Self { root: Some(root), scopes, ..Self::detached()? })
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
        let source_error =
            |e: cel_extract::Error| Error::SourceRead { root: root.display().to_string(), reason: e.to_string() };
        let registry = Registry::standard();
        let spec = registry.spec(Language::Typescript).map_err(source_error)?;
        let read = read_snapshot(root, &[spec]).map_err(source_error)?;
        let mut hits = Vec::new();
        for scope in &self.scopes {
            let limits_to = |rule: &RuleDef| rule.codebase().is_none_or(|name| scope.codebase() == Some(name));
            let rules: Vec<&RuleDef> = rules.iter().copied().filter(|rule| limits_to(rule)).collect();
            if !rules.is_empty() {
                let tree = SourceTree::of(&read, scope, &registry, spec).map_err(source_error)?;
                self.run_in(scope, &tree, model, &rules, &mut hits)?;
            }
        }
        Ok(hits)
    }
}

impl ImportEngine {
    /// Evaluates `rules` over `tree`, the source files of `scope`.
    fn run_in(
        &self,
        scope: &CodeScope,
        tree: &SourceTree,
        model: &Model,
        rules: &[&RuleDef],
        hits: &mut Vec<Hit>,
    ) -> Result<(), Error> {
        let owners = file_owners(model, scope);
        let label = scope.codebase().map_or_else(String::new, |name| format!("{name}: "));
        for rule in rules {
            let mut flag = |file: &str, detail: String| {
                let element = owners.get(file).map(|id| Ref::Node((*id).clone()));
                hits.push(Hit { rule: rule.name().clone(), element, detail: Some(format!("{label}{detail}")) });
            };
            match rule.spec() {
                RuleSpec::ForbidImports { paths, specifiers } => {
                    let (paths, specifiers) = (globs(rule.name(), paths)?, globs(rule.name(), specifiers)?);
                    forbid_imports(tree, &paths, &specifiers, &mut flag);
                }
                RuleSpec::ForbidCrossImports { from, into } => {
                    let (from, into) = (globs(rule.name(), from)?, globs(rule.name(), into)?);
                    forbid_cross_imports(tree, &from, &into, &mut flag);
                }
                RuleSpec::ForbidStringLiterals { patterns, allowed_in } => {
                    let (patterns, allowed_in) = (globs(rule.name(), patterns)?, globs(rule.name(), allowed_in)?);
                    forbid_string_literals(tree, &patterns, &allowed_in, &mut flag);
                }
                _ => return Err(Error::UnsupportedSpec { engine: self.id.clone(), rule: rule.name().clone() }),
            }
            for (path, reason) in &tree.unreadable {
                flag(path, format!("could not be read, so its imports are unchecked: {reason}"));
            }
        }
        Ok(())
    }
}

/// The TypeScript files of one codebase, with what the rules need from each.
struct SourceTree {
    scans: BTreeMap<String, SourceScan>,
    /// Imports of project files that resolved to another project file.
    edges: Vec<ImportEdge>,
    unreadable: Vec<(String, String)>,
}

impl SourceTree {
    /// The files of `read` that `scope` holds, by their path in it.
    fn of(
        read: &SnapshotRead,
        scope: &CodeScope,
        registry: &Registry,
        spec: &LanguageSpec,
    ) -> Result<Self, cel_extract::Error> {
        let held = |(path, text): (&String, &String)| Some((scope.path_of(path)?.to_owned(), text.clone()));
        let snapshot: Snapshot = read.snapshot.iter().filter_map(held).collect();
        let mut scans = BTreeMap::new();
        for (path, text) in snapshot.iter().filter(|(path, _)| spec.reads_source(path)) {
            scans.insert(path.clone(), scan_typescript(path, text)?);
        }
        let edges = registry.extract_each(&snapshot)?.into_values().flat_map(|e| e.extraction.imports).collect();
        let skipped = read.skipped.iter().filter_map(|s| Some((scope.path_of(&s.path)?.to_owned(), s.reason.clone())));
        Ok(Self { scans, edges, unreadable: skipped.collect() })
    }
}

/// The first node (by id) that has a code ref into each file of `scope`, so a violation lands on the
/// model element that describes the file when there is one.
fn file_owners<'a>(model: &'a Model, scope: &CodeScope) -> BTreeMap<&'a str, &'a Id> {
    let mut owners = BTreeMap::new();
    for node in model.nodes.values() {
        for code_ref in node.code_refs.iter().filter(|code_ref| scope.in_repository(code_ref).is_some()) {
            owners.entry(code_ref.path.as_str()).or_insert(&node.id);
        }
    }
    owners
}

/// Fails with `BadGlob` when a glob of `rule` does not parse. A run without a source tree never
/// reads them, so a rule is checked with this before it is saved.
pub fn check_globs(rule: &RuleDef) -> Result<(), Error> {
    let lists = match rule.spec() {
        RuleSpec::ForbidImports { paths, specifiers } => [paths, specifiers],
        RuleSpec::ForbidCrossImports { from, into } => [from, into],
        RuleSpec::ForbidStringLiterals { patterns, allowed_in } => [patterns, allowed_in],
        _ => return Ok(()),
    };
    lists.into_iter().try_for_each(|list| globs(rule.name(), list).map(drop))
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
