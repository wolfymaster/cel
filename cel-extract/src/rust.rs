//! Rust extraction: crates from `Cargo.toml`, the module tree from `mod` declarations, exported
//! items and `use` edges, all from source text alone.

mod facts;
mod manifest;

use std::collections::{BTreeMap, BTreeSet};

use tree_sitter::Parser;

use crate::error::Error;
use crate::extraction::{Extraction, Extractor, ImportEdge, SkipReason, SkippedPath, Snapshot, UnresolvedImport};
use crate::language::ConfigWarning;
use crate::resolve::UnresolvedReason;

use facts::{FileFacts, UseRef, parse_file};
use manifest::{RustCrate, discover, join_path, parent_dir};

pub(crate) use manifest::CARGO_TOML;

/// How many `use` aliases a path may pass through before the resolver stops following them; it
/// bounds alias cycles (`use a::b as c` in a module that `c` names).
const MAX_ALIAS_HOPS: usize = 8;

/// Extractor for Rust (`.rs`), backed by the tree-sitter grammar and the `Cargo.toml` files of
/// the snapshot.
///
/// Modules. A module is a source file (its repo-relative path). Every `Cargo.toml` with a
/// `[package]` is a crate rooted at its directory; its library root (`src/lib.rs` or `[lib] path`)
/// and each other root (`src/main.rs`, `src/bin/*.rs`, `src/bin/*/main.rs`, `tests/*.rs`,
/// `tests/*/main.rs`, the same for `examples/` and `benches/`, and every `[[bin]]`, `[[test]]`,
/// `[[example]]`, `[[bench]]` entry; `autobins`, `autotests`, `autoexamples` and `autobenches` set
/// to `false` turn the conventional ones off) start a module tree that follows `mod x;` to `x.rs`
/// or `x/mod.rs` (relative to the module directory of the declaring file: the file's directory for
/// `lib.rs`, `main.rs`, `mod.rs` and crate roots, `<stem>/` for any other file) or to the `#[path]`
/// file; a `#[path]` file is treated like a `mod.rs` for its own children. Inline `mod x { }`
/// blocks belong to the file that contains them. A file reached from several roots is resolved
/// against the first one (library, then the others in path order); of two `#[cfg]` alternatives for
/// one module the first wins. A `.rs` file that no root reaches, or that no `Cargo.toml` covers, is
/// skipped as `NotInModuleTree`. A `mod x;` that names no file is reported as `ModuleFileMissing`.
/// The build script (`build.rs`, the `package.build` path, none when `build = false`) is skipped as
/// `BuildScript`, and so is everything under the `target` directory beside a `Cargo.toml`
/// (`CargoTarget`); a `target` module directory elsewhere is ordinary source.
///
/// Imports. `mod x;`, `use` (groups, globs, renames, `pub use`) and `extern crate` give file to file
/// edges. A path starts at `crate`, `self`, `super` (repeatable), a child module of the current
/// module, a name imported into the current module (an `as` alias or `extern crate .. as ..`
/// included), or a dependency of the crate that is another crate of the repository. Dependencies come
/// from `[dependencies]`, `[target.*.dependencies]` and, for tests, examples and benches,
/// `[dev-dependencies]`, including `package =` renames and `workspace = true` entries; a
/// dependency maps to a repository crate by its `path` or else by its package name, and resolves
/// to that crate's library root. A binary, test, example or bench also reaches its own crate's
/// library by name. Any other first segment (`std`, `core`, `alloc`, external crates, items in
/// scope) is external and gives no edge; a crate that is not a declared dependency is external too.
/// Segments are followed while they name modules, or names a module's `use` declarations bring in
/// that lead to a module (so `pub use inner::sub;` makes `crate::sub` a module path); the rest are
/// items of the last module reached, so the edge goes to that module's file. The path is
/// unresolved (`NotFound`) when, after the last module reached, a lowercase segment remains that
/// is followed by more segments or by a glob (it would have to be a module that does not exist),
/// unless that module has a glob `use` that might supply it or the segment is a name its `use`
/// declarations import; it is also unresolved when `super` climbs above the crate root. `use`
/// declarations inside function bodies are not followed. No self edges; edges are deduplicated.
///
/// Symbols. Exported means plain `pub`; `pub(crate)`, `pub(super)`, `pub(self)` and `pub(in ..)`
/// are not exported. Exported: `fn`, `struct`, `union` (as a struct), `enum`, `trait`, `type`,
/// `const`, `static`, items of `extern` blocks (functions and statics), inline `pub mod` (Module)
/// and `#[macro_export] macro_rules!` (Macro, named `name!`, whatever module declares it). Items
/// inside an inline module are named `module::item` and only count when every enclosing module is
/// `pub`. `pub` members of an inherent `impl Type { }` (generics, path and `dyn` stripped) are
/// named `Type::member`: functions are Methods, consts Const, types TypeAlias; the type's own
/// visibility is not tracked. Trait impls are skipped entirely, and so are `pub use` re-exports
/// (they give edges, not symbols). Raw identifiers lose their `r#`. A function, const or static
/// that shares its name with a type or module of the same file gets `()` appended (`json()`), so
/// both keep distinct keys; two declarations of one name in one namespace (`#[cfg]` alternatives)
/// keep the first. The body hash covers the item text without outer attributes and doc comments,
/// with the item's own name masked.
///
/// Limits. `#[cfg]` is not evaluated; items generated by macros other than `macro_rules!`
/// definitions are invisible; `include!` is not followed; build script output is invisible.
#[derive(Clone, Debug)]
pub struct RustExtractor {
    crates: Vec<RustCrate>,
    target_prefixes: Vec<String>,
}

impl RustExtractor {
    /// Reads the `Cargo.toml` files in `snapshot`. A manifest it cannot use is reported as a
    /// warning and its crate is left out.
    pub fn from_manifests(snapshot: &Snapshot) -> (Self, Vec<ConfigWarning>) {
        let found = discover(snapshot);
        (Self { crates: found.crates, target_prefixes: found.target_prefixes }, found.warnings)
    }
}

/// One module tree: every file reachable from one crate root by `mod` declarations. Module paths
/// are relative to the root (`[]` is the root file itself).
struct Tree {
    crate_index: usize,
    is_lib: bool,
    /// Tests, examples and benches: they also see `[dev-dependencies]`.
    dev: bool,
    /// Module path (inline modules included) to the file that holds it.
    modules: BTreeMap<Vec<String>, String>,
    /// File to its own module path.
    files: BTreeMap<String, Vec<String>>,
    /// Crate names usable as a first path segment, to the library tree they mean.
    crate_names: BTreeMap<String, usize>,
}

#[derive(Default)]
struct Edges {
    imports: BTreeSet<ImportEdge>,
    unresolved: Vec<UnresolvedImport>,
    seen_unresolved: BTreeSet<(String, String)>,
}

impl Edges {
    fn link(&mut self, from: &str, to: &str) {
        if from != to {
            self.imports.insert(ImportEdge { from: from.to_string(), to: to.to_string() });
        }
    }

    fn miss(&mut self, from: &str, specifier: String, reason: UnresolvedReason) {
        if self.seen_unresolved.insert((from.to_string(), specifier.clone())) {
            self.unresolved.push(UnresolvedImport { from: from.to_string(), specifier, reason });
        }
    }
}

struct TreeBuilder<'a> {
    facts: &'a BTreeMap<String, FileFacts>,
    edges: &'a mut Edges,
}

impl TreeBuilder<'_> {
    fn build(&mut self, root: &str, crate_index: usize, is_lib: bool, dev: bool) -> Tree {
        let mut tree = Tree {
            crate_index,
            is_lib,
            dev,
            modules: BTreeMap::new(),
            files: BTreeMap::new(),
            crate_names: BTreeMap::new(),
        };
        self.visit(&mut tree, root, Vec::new(), parent_dir(root).to_string());
        tree
    }

    /// Adds `file` as module `module`; `child_dir` is where its `mod x;` children are looked up.
    fn visit(&mut self, tree: &mut Tree, file: &str, module: Vec<String>, child_dir: String) {
        if tree.files.contains_key(file) {
            return;
        }
        tree.files.insert(file.to_string(), module.clone());
        tree.modules.entry(module.clone()).or_insert_with(|| file.to_string());
        let Some(facts) = self.facts.get(file) else {
            return;
        };
        for inline in &facts.inline_mods {
            let path: Vec<String> = module.iter().chain(inline).cloned().collect();
            tree.modules.entry(path).or_insert_with(|| file.to_string());
        }
        for decl in &facts.mod_decls {
            let nested_dir = join_path(&child_dir, &decl.inline.join("/"));
            let found = match (&decl.path_attr, nested_dir) {
                (Some(rel), Some(nested)) => {
                    let base = if decl.inline.is_empty() { parent_dir(file).to_string() } else { nested };
                    join_path(&base, rel).map(|f| (f.clone(), parent_dir(&f).to_string()))
                }
                (None, Some(nested)) => [
                    join_path(&nested, &format!("{}.rs", decl.name)),
                    join_path(&nested, &format!("{}/mod.rs", decl.name)),
                ]
                .into_iter()
                .flatten()
                .find(|f| self.facts.contains_key(f))
                .and_then(|f| join_path(&nested, &decl.name).map(|dir| (f, dir))),
                (_, None) => None,
            };
            match found.filter(|(f, _)| self.facts.contains_key(f)) {
                Some((child, dir)) => {
                    self.edges.link(file, &child);
                    let child_module: Vec<String> =
                        module.iter().chain(&decl.inline).cloned().chain([decl.name.clone()]).collect();
                    self.visit(tree, &child, child_module, dir);
                }
                None => self.edges.miss(file, decl.specifier(), UnresolvedReason::ModuleFileMissing),
            }
        }
    }
}

/// The names a module's `use` declarations bring into scope.
#[derive(Default)]
struct Scope {
    /// Bound name to the path it was imported from.
    names: BTreeMap<String, Vec<String>>,
    has_glob: bool,
}

enum UseOutcome {
    File(String),
    External,
    Unresolved,
}

/// Where a path starts: a module of some tree with the segments still to follow.
enum Entry {
    At { tree: usize, module: Vec<String>, rest: Vec<String> },
    External,
    Unresolved,
}

/// How far a path followed modules. `accounted` is set when the next segment is a name some
/// `use` imports, so it is known to exist even though it is not a module.
struct Walked {
    tree: usize,
    module: Vec<String>,
    leftover: Vec<String>,
    accounted: bool,
}

struct UseResolver<'a> {
    trees: &'a [Tree],
    scopes: BTreeMap<(usize, Vec<String>), Scope>,
}

impl UseResolver<'_> {
    fn scope(&self, tree: usize, module: &[String]) -> Option<&Scope> {
        self.scopes.get(&(tree, module.to_vec()))
    }

    fn entry(&self, tree: usize, current: &[String], segments: &[String], hops: usize) -> Entry {
        let Some(first) = segments.first() else {
            return Entry::External;
        };
        let here = &self.trees[tree];
        match first.as_str() {
            "crate" => Entry::At { tree, module: Vec::new(), rest: segments[1..].to_vec() },
            "self" => Entry::At { tree, module: current.to_vec(), rest: segments[1..].to_vec() },
            "super" => {
                let ups = segments.iter().take_while(|s| *s == "super").count();
                if ups > current.len() {
                    return Entry::Unresolved;
                }
                Entry::At { tree, module: current[..current.len() - ups].to_vec(), rest: segments[ups..].to_vec() }
            }
            name => {
                let child: Vec<String> = current.iter().cloned().chain([name.to_string()]).collect();
                if here.modules.contains_key(&child) {
                    return Entry::At { tree, module: current.to_vec(), rest: segments.to_vec() };
                }
                if let Some(&lib) = here.crate_names.get(name) {
                    return Entry::At { tree: lib, module: Vec::new(), rest: segments[1..].to_vec() };
                }
                let imported = self.scope(tree, current).and_then(|s| s.names.get(name));
                match imported.filter(|_| hops < MAX_ALIAS_HOPS) {
                    Some(target) => match self.entry(tree, current, target, hops + 1) {
                        Entry::At { tree, module, rest } => {
                            let walked = self.walk(tree, module, &rest, hops + 1);
                            if walked.leftover.is_empty() && !walked.accounted {
                                Entry::At { tree: walked.tree, module: walked.module, rest: segments[1..].to_vec() }
                            } else {
                                Entry::External
                            }
                        }
                        other => other,
                    },
                    None => Entry::External,
                }
            }
        }
    }

    /// Follows `rest` from `module` of `tree` while its segments name modules or imports of modules.
    fn walk(&self, mut tree: usize, mut module: Vec<String>, rest: &[String], hops: usize) -> Walked {
        for (index, segment) in rest.iter().enumerate() {
            let mut next = module.clone();
            next.push(segment.clone());
            if self.trees[tree].modules.contains_key(&next) {
                module = next;
                continue;
            }
            let imported = self.scope(tree, &module).and_then(|s| s.names.get(segment));
            let Some(target) = imported.filter(|_| hops < MAX_ALIAS_HOPS) else {
                return Walked { tree, module, leftover: rest[index..].to_vec(), accounted: false };
            };
            if let Entry::At { tree: t, module: m, rest: r } = self.entry(tree, &module, target, hops + 1) {
                let walked = self.walk(t, m, &r, hops + 1);
                if walked.leftover.is_empty() && !walked.accounted {
                    tree = walked.tree;
                    module = walked.module;
                    continue;
                }
            }
            return Walked { tree, module, leftover: rest[index..].to_vec(), accounted: true };
        }
        Walked { tree, module, leftover: Vec::new(), accounted: false }
    }

    fn resolve(&self, tree: usize, current: &[String], reference: &UseRef) -> UseOutcome {
        match self.entry(tree, current, &reference.segments, 0) {
            Entry::External => UseOutcome::External,
            Entry::Unresolved => UseOutcome::Unresolved,
            Entry::At { tree, module, rest } => {
                let walked = self.walk(tree, module, &rest, 0);
                let module_like =
                    walked.leftover.first().is_some_and(|s| s.chars().next().is_some_and(char::is_lowercase));
                let supplied_by_glob = self.scope(walked.tree, &walked.module).is_some_and(|s| s.has_glob);
                let missing_module = module_like && (walked.leftover.len() > 1 || reference.glob);
                if missing_module && !walked.accounted && !supplied_by_glob {
                    return UseOutcome::Unresolved;
                }
                match self.trees[walked.tree].modules.get(&walked.module) {
                    Some(file) => UseOutcome::File(file.clone()),
                    None => UseOutcome::Unresolved,
                }
            }
        }
    }
}

impl Extractor for RustExtractor {
    fn extract(&self, snapshot: &Snapshot) -> Result<Extraction, Error> {
        let mut parser = Parser::new();
        parser.set_language(&tree_sitter_rust::LANGUAGE.into())?;
        let build_scripts: BTreeSet<&str> = self.crates.iter().filter_map(|c| c.build_script.as_deref()).collect();

        let mut out = Extraction::default();
        let mut facts: BTreeMap<String, FileFacts> = BTreeMap::new();
        for (path, text) in snapshot.iter().filter(|(path, _)| path.ends_with(".rs")) {
            if path.contains('#') {
                out.skipped.push(SkippedPath { path: path.clone(), reason: SkipReason::ReservedCharacter });
            } else if build_scripts.contains(path.as_str()) {
                out.skipped.push(SkippedPath { path: path.clone(), reason: SkipReason::BuildScript });
            } else if self.target_prefixes.iter().any(|prefix| path.starts_with(prefix.as_str())) {
                out.skipped.push(SkippedPath { path: path.clone(), reason: SkipReason::CargoTarget });
            } else {
                facts.insert(path.clone(), parse_file(&mut parser, path, text)?);
            }
        }

        let mut edges = Edges::default();
        let mut builder = TreeBuilder { facts: &facts, edges: &mut edges };
        let mut trees: Vec<Tree> = Vec::new();
        let mut lib_trees: BTreeMap<usize, usize> = BTreeMap::new();
        for (index, krate) in self.crates.iter().enumerate() {
            if let Some(lib) = krate.lib_root.as_deref().filter(|f| facts.contains_key(*f)) {
                lib_trees.insert(index, trees.len());
                trees.push(builder.build(lib, index, true, false));
            }
            for root in krate.roots.iter().filter(|r| facts.contains_key(&r.file)) {
                trees.push(builder.build(&root.file, index, false, root.dev));
            }
        }
        for tree in &mut trees {
            let krate = &self.crates[tree.crate_index];
            for dev in [false, true] {
                for dep in krate.dependencies.iter().filter(|d| d.dev == dev && (!dev || tree.dev)) {
                    if let Some(&lib) = lib_trees.get(&dep.crate_index) {
                        tree.crate_names.entry(dep.name.clone()).or_insert(lib);
                    }
                }
            }
            if let (false, Some(&own)) = (tree.is_lib, lib_trees.get(&tree.crate_index)) {
                tree.crate_names.entry(krate.name.clone()).or_insert(own);
            }
        }

        let mut scopes: BTreeMap<(usize, Vec<String>), Scope> = BTreeMap::new();
        for (index, tree) in trees.iter().enumerate() {
            for (file, module) in &tree.files {
                for reference in &facts[file].uses {
                    let at: Vec<String> = module.iter().chain(&reference.inline).cloned().collect();
                    let scope = scopes.entry((index, at)).or_default();
                    match (&reference.bound, reference.glob) {
                        (_, true) => scope.has_glob = true,
                        (Some(name), false) => {
                            scope.names.entry(name.clone()).or_insert_with(|| reference.segments.clone());
                        }
                        (None, false) => {}
                    }
                }
            }
        }

        let resolver = UseResolver { trees: &trees, scopes };
        let mut owned: BTreeSet<&str> = BTreeSet::new();
        for (index, tree) in trees.iter().enumerate() {
            for (file, module) in &tree.files {
                if !owned.insert(file) {
                    continue;
                }
                for reference in &facts[file].uses {
                    let current: Vec<String> = module.iter().chain(&reference.inline).cloned().collect();
                    match resolver.resolve(index, &current, reference) {
                        UseOutcome::File(target) => edges.link(file, &target),
                        UseOutcome::External => {}
                        UseOutcome::Unresolved => edges.miss(file, reference.specifier(), UnresolvedReason::NotFound),
                    }
                }
            }
        }

        for (path, file_facts) in &facts {
            if !owned.contains(path.as_str()) {
                out.skipped.push(SkippedPath { path: path.clone(), reason: SkipReason::NotInModuleTree });
                continue;
            }
            out.modules.push(path.clone());
            out.symbols.extend(file_facts.symbols.iter().cloned());
            if file_facts.has_errors {
                out.syntax_errors.push(path.clone());
            }
        }
        out.symbols.sort_by(|a, b| (&a.module, &a.name).cmp(&(&b.module, &b.name)));
        out.imports = edges.imports.into_iter().collect();
        out.unresolved = edges.unresolved;
        out.unresolved.sort_by(|a, b| (&a.from, &a.specifier).cmp(&(&b.from, &b.specifier)));
        out.skipped.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extraction::{Symbol, SymbolKind};
    use crate::language::{Language, Registry};
    use crate::snapshot::read_snapshot;

    fn snapshot(files: &[(&str, &str)]) -> Snapshot {
        files.iter().map(|(p, t)| (p.to_string(), t.to_string())).collect()
    }

    fn extract(files: &[(&str, &str)]) -> Extraction {
        let snap = snapshot(files);
        let (extractor, warnings) = RustExtractor::from_manifests(&snap);
        assert!(warnings.is_empty(), "{warnings:?}");
        extractor.extract(&snap).unwrap()
    }

    const CARGO: &str = "[package]\nname = \"app\"\n";

    fn edges(got: &Extraction) -> Vec<(&str, &str)> {
        got.imports.iter().map(|e| (e.from.as_str(), e.to.as_str())).collect()
    }

    #[test]
    fn test_mod_resolution_table() {
        struct Case {
            name: &'static str,
            files: Vec<(&'static str, &'static str)>,
            edges: Vec<(&'static str, &'static str)>,
            missing: Vec<&'static str>,
        }
        let cases = [
            Case {
                name: "x.rs and x/mod.rs",
                files: vec![("src/lib.rs", "mod a;\nmod b;"), ("src/a.rs", ""), ("src/b/mod.rs", "")],
                edges: vec![("src/lib.rs", "src/a.rs"), ("src/lib.rs", "src/b/mod.rs")],
                missing: vec![],
            },
            Case {
                name: "nested from a non-root file",
                files: vec![
                    ("src/lib.rs", "mod a;"),
                    ("src/a.rs", "mod b;"),
                    ("src/a/b.rs", "mod c;"),
                    ("src/a/b/c.rs", ""),
                ],
                edges: vec![("src/a.rs", "src/a/b.rs"), ("src/a/b.rs", "src/a/b/c.rs"), ("src/lib.rs", "src/a.rs")],
                missing: vec![],
            },
            Case {
                name: "nested from mod.rs uses its own dir",
                files: vec![("src/lib.rs", "mod a;"), ("src/a/mod.rs", "mod b;"), ("src/a/b.rs", "")],
                edges: vec![("src/a/mod.rs", "src/a/b.rs"), ("src/lib.rs", "src/a/mod.rs")],
                missing: vec![],
            },
            Case {
                name: "path attribute",
                files: vec![
                    ("src/lib.rs", "#[path = \"gen/other.rs\"]\nmod a;"),
                    ("src/gen/other.rs", "mod b;"),
                    ("src/gen/b.rs", ""),
                ],
                edges: vec![("src/gen/other.rs", "src/gen/b.rs"), ("src/lib.rs", "src/gen/other.rs")],
                missing: vec![],
            },
            Case {
                name: "nested mod inside an inline module resolves under its directory",
                files: vec![("src/lib.rs", "mod outer { mod inner; }"), ("src/outer/inner.rs", "")],
                edges: vec![("src/lib.rs", "src/outer/inner.rs")],
                missing: vec![],
            },
            Case {
                name: "missing file",
                files: vec![("src/lib.rs", "mod gone;\nmod here;"), ("src/here.rs", "")],
                edges: vec![("src/lib.rs", "src/here.rs")],
                missing: vec!["gone"],
            },
            Case {
                name: "mod cycle via path attribute terminates",
                files: vec![("src/lib.rs", "#[path = \"lib.rs\"]\nmod me;")],
                edges: vec![],
                missing: vec![],
            },
        ];
        for case in cases {
            let mut files = case.files.clone();
            files.push(("Cargo.toml", CARGO));
            let got = extract(&files);
            assert_eq!(edges(&got), case.edges, "{}", case.name);
            let missing: Vec<&str> = got
                .unresolved
                .iter()
                .filter(|u| u.reason == UnresolvedReason::ModuleFileMissing)
                .map(|u| u.specifier.as_str())
                .collect();
            assert_eq!(missing, case.missing, "{}", case.name);
        }
    }

    #[test]
    fn test_use_resolution_table() {
        let base = [
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "mod a;\nmod b;\npub mod c;"),
            ("src/a.rs", "mod deep;"),
            ("src/a/deep.rs", ""),
            ("src/b.rs", ""),
            ("src/c.rs", ""),
        ];
        let cases = [
            ("crate path", "use crate::b::Thing;", vec![("src/a.rs", "src/b.rs")], vec![]),
            ("item in crate root", "use crate::Root;", vec![("src/a.rs", "src/lib.rs")], vec![]),
            ("self path", "use self::deep::X;", vec![], vec![]),
            ("child module without prefix", "use deep::X;", vec![], vec![]),
            ("super", "use super::b::X;", vec![("src/a.rs", "src/b.rs")], vec![]),
            ("group", "use crate::{b::X, c::Y};", vec![("src/a.rs", "src/b.rs"), ("src/a.rs", "src/c.rs")], vec![]),
            ("glob", "use crate::c::*;", vec![("src/a.rs", "src/c.rs")], vec![]),
            ("rename", "use crate::c::Y as Z;", vec![("src/a.rs", "src/c.rs")], vec![]),
            ("pub use", "pub use crate::c::Y;", vec![("src/a.rs", "src/c.rs")], vec![]),
            ("std", "use std::collections::BTreeMap;", vec![], vec![]),
            ("external crate", "use serde::Serialize;", vec![], vec![]),
            ("extern crate", "extern crate serde;", vec![], vec![]),
            ("type inside a module", "use crate::c::Type::Variant;", vec![("src/a.rs", "src/c.rs")], vec![]),
            ("missing module then item", "use crate::nope::Thing;", vec![], vec!["crate::nope::Thing"]),
            ("missing module glob", "use crate::nope::*;", vec![], vec!["crate::nope::*"]),
            ("missing module deep", "use crate::b::nope::Thing;", vec![], vec!["crate::b::nope::Thing"]),
            ("lowercase item is plausible", "use crate::b::helper;", vec![("src/a.rs", "src/b.rs")], vec![]),
            ("super above the root", "use super::super::x::Y;", vec![], vec!["super::super::x::Y"]),
        ];
        for (name, line, want_edges, want_unresolved) in cases {
            let mut files = base.to_vec();
            let a_text = format!("mod deep;\n{line}");
            files[2] = ("src/a.rs", a_text.as_str());
            let got = extract(&files);
            let mut want: Vec<(&str, &str)> = vec![
                ("src/a.rs", "src/a/deep.rs"),
                ("src/lib.rs", "src/a.rs"),
                ("src/lib.rs", "src/b.rs"),
                ("src/lib.rs", "src/c.rs"),
            ];
            want.extend(want_edges);
            want.sort();
            assert_eq!(edges(&got), want, "{name}");
            let unresolved: Vec<&str> = got.unresolved.iter().map(|u| u.specifier.as_str()).collect();
            assert_eq!(unresolved, want_unresolved, "{name}");
        }
    }

    #[test]
    fn test_use_resolution_super_super_and_inline_scopes() {
        let got = extract(&[
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "mod a;\nmod z;"),
            ("src/z.rs", ""),
            ("src/a.rs", "mod b;"),
            ("src/a/b.rs", "use super::super::z::Q;\nmod t { use super::super::super::z::R; use super::*; }"),
        ]);
        assert!(got.unresolved.is_empty(), "{:?}", got.unresolved);
        assert!(edges(&got).contains(&("src/a/b.rs", "src/z.rs")));
        assert!(edges(&got).iter().all(|(from, to)| from != to));
    }

    #[test]
    fn test_workspace_resolves_across_crates() {
        let files = [
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
            (
                "crates/app/Cargo.toml",
                "[package]\nname = \"app\"\n[dependencies]\ncore-lib = { path = \"../core_lib\" }\n",
            ),
            (
                "crates/app/src/main.rs",
                "use core_lib::x::Y;\nuse core_lib::top;\nuse core_lib::x::missing::Z;\nfn main() {}",
            ),
            ("crates/core_lib/Cargo.toml", "[package]\nname = \"core-lib\"\n"),
            ("crates/core_lib/src/lib.rs", "pub mod x;"),
            ("crates/core_lib/src/x.rs", "pub struct Y;"),
        ];
        let got = extract(&files);
        assert_eq!(
            edges(&got),
            [
                ("crates/app/src/main.rs", "crates/core_lib/src/lib.rs"),
                ("crates/app/src/main.rs", "crates/core_lib/src/x.rs"),
                ("crates/core_lib/src/lib.rs", "crates/core_lib/src/x.rs"),
            ]
        );
        assert_eq!(got.unresolved.len(), 1);
        assert_eq!(got.unresolved[0].specifier, "core_lib::x::missing::Z");
        assert_eq!(got.modules.len(), 3);
    }

    #[test]
    fn test_crate_outside_a_workspace_still_resolves() {
        let files = [
            ("Cargo.toml", "[workspace]\nmembers = [\"a\"]\n"),
            ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("a/src/lib.rs", ""),
            ("loose/Cargo.toml", "[package]\nname = \"loose\"\n[dependencies]\na = { path = \"../a\" }\n"),
            ("loose/src/main.rs", "use a::Thing;"),
        ];
        let got = extract(&files);
        assert_eq!(edges(&got), [("loose/src/main.rs", "a/src/lib.rs")]);
    }

    #[test]
    fn test_tests_and_examples_are_roots_and_use_the_library() {
        let files = [
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "pub mod m;"),
            ("src/m.rs", ""),
            ("tests/it.rs", "use app::m::X;\nmod helpers;"),
            ("tests/helpers.rs", ""),
            ("examples/e.rs", "use app::m::X;"),
        ];
        let got = extract(&files);
        assert_eq!(got.modules, ["examples/e.rs", "src/lib.rs", "src/m.rs", "tests/helpers.rs", "tests/it.rs"]);
        assert!(edges(&got).contains(&("tests/it.rs", "src/m.rs")));
        assert!(edges(&got).contains(&("tests/it.rs", "tests/helpers.rs")));
        assert!(edges(&got).contains(&("examples/e.rs", "src/m.rs")));
    }

    #[test]
    fn test_skips_build_scripts_orphans_and_reserved_characters() {
        let files = [
            ("Cargo.toml", CARGO),
            ("build.rs", "fn main() {}"),
            ("src/lib.rs", ""),
            ("src/orphan.rs", "pub fn f() {}"),
            ("src/a#b.rs", ""),
            ("stray/other.rs", ""),
        ];
        let got = extract(&files);
        assert_eq!(got.modules, ["src/lib.rs"]);
        assert!(got.symbols.is_empty());
        let skipped: Vec<(&str, SkipReason)> = got.skipped.iter().map(|s| (s.path.as_str(), s.reason)).collect();
        assert_eq!(
            skipped,
            [
                ("build.rs", SkipReason::BuildScript),
                ("src/a#b.rs", SkipReason::ReservedCharacter),
                ("src/orphan.rs", SkipReason::NotInModuleTree),
                ("stray/other.rs", SkipReason::NotInModuleTree),
            ]
        );
    }

    #[test]
    fn test_syntax_errors_are_reported_and_facts_kept() {
        let got = extract(&[("Cargo.toml", CARGO), ("src/lib.rs", "pub fn ok() {}\npub fn broken( {")]);
        assert_eq!(got.syntax_errors, ["src/lib.rs"]);
        assert!(got.symbols.iter().any(|s| s.name == "ok"));
    }

    #[test]
    fn test_extract_is_deterministic_and_sorted() {
        let files = [
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "pub mod b;\npub mod a;\npub fn z() {}\npub fn y() {}"),
            ("src/a.rs", "pub fn f() {}"),
            ("src/b.rs", "use crate::a::f;\npub fn g() {}"),
        ];
        let first = extract(&files);
        let mut reversed = files;
        reversed.reverse();
        assert_eq!(first, extract(&reversed));
        let names: Vec<(&str, &str)> = first.symbols.iter().map(|s| (s.module.as_str(), s.name.as_str())).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        assert_eq!(first.modules, ["src/a.rs", "src/b.rs", "src/lib.rs"]);
    }

    #[test]
    fn test_rust_symbols_record_the_lines_they_span() {
        let source = "pub fn f() {\n}\n\npub struct S {\n    pub x: u8,\n}\n";
        let got: Vec<(String, u32, u32)> = extract(&[("Cargo.toml", CARGO), ("src/lib.rs", source)])
            .symbols
            .iter()
            .map(|s| {
                let lines = s.lines.expect("every extracted symbol has lines");
                (s.name.clone(), lines.start, lines.end)
            })
            .collect();
        let want = [("S", 4, 6), ("f", 1, 2)];
        let want: Vec<_> = want.iter().map(|(n, s, e)| (n.to_string(), *s, *e)).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn test_rename_keeps_the_body_hash() {
        let hash = |name: &str| -> Symbol {
            let text = format!("pub fn {name}(x: u8) -> u8 {{ {name}_helper(x) }}");
            extract(&[("Cargo.toml", CARGO), ("src/lib.rs", text.as_str())]).symbols.remove(0)
        };
        let a = hash("old");
        let b = hash("new");
        assert_eq!(a.kind, SymbolKind::Function);
        assert_ne!(a.name, b.name);
        assert_eq!(a.file, None);
        assert_eq!(
            a.body_hash,
            extract(&[("Cargo.toml", CARGO), ("src/lib.rs", "pub fn old(x: u8) -> u8 { old_helper(x) }")]).symbols[0]
                .body_hash
        );
    }

    #[test]
    fn test_registry_extracts_an_on_disk_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: &str, text: &str| {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
        write(
            "crates/app/Cargo.toml",
            "[package]\nname = \"app\"\n[dependencies]\ncore-lib = { path = \"../core_lib\" }\n",
        );
        write("crates/app/src/main.rs", "use core_lib::Y;\nfn main() {}\n");
        write("crates/core_lib/Cargo.toml", "[package]\nname = \"core-lib\"\n");
        write("crates/core_lib/src/lib.rs", "pub struct Y;\nimpl Y { pub fn new() -> Y { Y } }\n");
        write("crates/core_lib/build.rs", "fn main() {}\n");
        write("target/debug/junk.rs", "pub fn nope() {}\n");

        let registry = Registry::standard();
        let spec = registry.spec(Language::Rust).unwrap();
        let read = read_snapshot(dir.path(), &[spec]).unwrap();
        let got = registry.extract(&read.snapshot).unwrap();
        assert!(got.warnings.is_empty(), "{:?}", got.warnings);
        let extraction = got.extraction;
        assert_eq!(extraction.modules, ["crates/app/src/main.rs", "crates/core_lib/src/lib.rs"]);
        assert_eq!(edges(&extraction), [("crates/app/src/main.rs", "crates/core_lib/src/lib.rs")]);
        let names: Vec<&str> = extraction.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Y", "Y::new"]);
        let skipped: Vec<(&str, SkipReason)> = extraction.skipped.iter().map(|s| (s.path.as_str(), s.reason)).collect();
        assert_eq!(
            skipped,
            [("crates/core_lib/build.rs", SkipReason::BuildScript), ("target/debug/junk.rs", SkipReason::CargoTarget)]
        );
    }

    fn extract_with_warnings(files: &[(&str, &str)]) -> (Extraction, Vec<ConfigWarning>) {
        let snap = snapshot(files);
        let (extractor, warnings) = RustExtractor::from_manifests(&snap);
        (extractor.extract(&snap).unwrap(), warnings)
    }

    fn unresolved(got: &Extraction) -> Vec<&str> {
        got.unresolved.iter().map(|u| u.specifier.as_str()).collect()
    }

    #[test]
    fn test_raw_identifiers_resolve_like_plain_ones() {
        let got = extract(&[
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "mod r#async;\npub fn r#type() {}\nuse crate::r#async::inner;"),
            ("src/async.rs", "pub fn inner() {}"),
        ]);
        assert_eq!(edges(&got), [("src/lib.rs", "src/async.rs")]);
        assert!(got.unresolved.is_empty(), "{:?}", got.unresolved);
        assert_eq!(got.symbols.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["inner", "type"]);
    }

    #[test]
    fn test_symbols_of_distinct_namespaces_keep_distinct_names() {
        let got = extract(&[
            ("Cargo.toml", CARGO),
            (
                "src/lib.rs",
                "pub mod json {}\npub fn json() {}\n#[macro_export]\nmacro_rules! vec2 { () => {} }\npub fn vec2() {}",
            ),
        ]);
        let names: Vec<&str> = got.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["json", "json()", "vec2", "vec2!"]);
    }

    #[test]
    fn test_dependency_rule_table() {
        struct Case {
            name: &'static str,
            app: &'static str,
            main: &'static str,
            edge: bool,
        }
        let cases = [
            Case {
                name: "path dependency",
                app: "[dependencies]\nb = { path = \"../b\" }",
                main: "use b::X;",
                edge: true,
            },
            Case { name: "undeclared crate is external", app: "", main: "use b::X;", edge: false },
            Case {
                name: "package rename",
                app: "[dependencies]\ncore2 = { package = \"b\", path = \"../b\" }",
                main: "use core2::X;",
                edge: true,
            },
            Case {
                name: "rename hides the original name",
                app: "[dependencies]\ncore2 = { package = \"b\", path = \"../b\" }",
                main: "use b::X;",
                edge: false,
            },
            Case { name: "name only", app: "[dependencies]\nb = \"1\"", main: "use b::X;", edge: true },
            Case {
                name: "workspace dependency",
                app: "[dependencies]\nb = { workspace = true }",
                main: "use b::X;",
                edge: true,
            },
            Case {
                name: "dev dependency is invisible to the binary",
                app: "[dev-dependencies]\nb = { path = \"../b\" }",
                main: "use b::X;",
                edge: false,
            },
            Case {
                name: "target dependency",
                app: "[target.'cfg(unix)'.dependencies]\nb = { path = \"../b\" }",
                main: "use b::X;",
                edge: true,
            },
        ];
        for case in cases {
            let app = format!("[package]\nname = \"app\"\n{}\n", case.app);
            let files = [
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"app\", \"b\"]\n[workspace.dependencies]\nb = { path = \"b\" }\n",
                ),
                ("app/Cargo.toml", app.as_str()),
                ("app/src/main.rs", case.main),
                ("b/Cargo.toml", "[package]\nname = \"b\"\n"),
                ("b/src/lib.rs", "pub struct X;"),
            ];
            let got = extract(&files);
            assert_eq!(edges(&got).contains(&("app/src/main.rs", "b/src/lib.rs")), case.edge, "{}", case.name);
        }
    }

    #[test]
    fn test_dev_dependencies_and_own_library_reach_tests_examples_and_benches() {
        let files = [
            ("Cargo.toml", "[workspace]\nmembers = [\"app\", \"util\"]\n"),
            ("app/Cargo.toml", "[package]\nname = \"app\"\n[dev-dependencies]\nutil = { path = \"../util\" }\n"),
            ("app/src/lib.rs", "pub mod m;"),
            ("app/src/m.rs", ""),
            ("app/src/main.rs", "use app::m::X;\nuse util::U;"),
            ("app/tests/it/main.rs", "use util::U;\nuse app::m::X;"),
            ("app/benches/b.rs", "use util::U;"),
            ("util/Cargo.toml", "[package]\nname = \"util\"\n"),
            ("util/src/lib.rs", ""),
        ];
        let got = extract(&files);
        let e = edges(&got);
        assert!(e.contains(&("app/src/main.rs", "app/src/m.rs")));
        assert!(!e.contains(&("app/src/main.rs", "util/src/lib.rs")));
        assert!(e.contains(&("app/tests/it/main.rs", "util/src/lib.rs")));
        assert!(e.contains(&("app/tests/it/main.rs", "app/src/m.rs")));
        assert!(e.contains(&("app/benches/b.rs", "util/src/lib.rs")));
    }

    #[test]
    fn test_extern_crate_alias_names_the_crate() {
        let files = [
            ("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\n"),
            ("a/Cargo.toml", "[package]\nname = \"a\"\n[dependencies]\nb = { path = \"../b\" }\n"),
            ("a/src/lib.rs", "extern crate b as bee;\nuse bee::X;"),
            ("b/Cargo.toml", "[package]\nname = \"b\"\n"),
            ("b/src/lib.rs", ""),
        ];
        let got = extract(&files);
        assert_eq!(edges(&got), [("a/src/lib.rs", "b/src/lib.rs")]);
    }

    #[test]
    fn test_reexported_modules_are_followed() {
        let cases = [
            ("pub use", "mod inner;\npub use inner::sub;", "use crate::sub::Z;", "src/inner/sub.rs"),
            ("renamed", "mod inner;\npub use inner::sub as alias;", "use crate::alias::Z;", "src/inner/sub.rs"),
            ("glob supplies it", "mod inner;\npub use inner::*;", "use crate::sub::Z;", "src/lib.rs"),
        ];
        for (name, lib, line, want) in cases {
            let consumer = format!("{line}\n");
            let got = extract(&[
                ("Cargo.toml", CARGO),
                ("src/lib.rs", &format!("{lib}\nmod user;")),
                ("src/inner.rs", "pub mod sub;"),
                ("src/inner/sub.rs", "pub struct Z;"),
                ("src/user.rs", consumer.as_str()),
            ]);
            assert!(got.unresolved.is_empty(), "{name}: {:?}", got.unresolved);
            let edge = got.imports.iter().find(|e| e.from == "src/user.rs").map(|e| e.to.as_str());
            assert_eq!(edge, Some(want), "{name}");
        }
    }

    #[test]
    fn test_cross_crate_reexport_is_followed() {
        let files = [
            ("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\n"),
            ("a/Cargo.toml", "[package]\nname = \"a\"\n[dependencies]\nb = { path = \"../b\" }\n"),
            ("a/src/lib.rs", "pub use b::m;\nmod user;"),
            ("a/src/user.rs", "use crate::m::Z;"),
            ("b/Cargo.toml", "[package]\nname = \"b\"\n"),
            ("b/src/lib.rs", "pub mod m;"),
            ("b/src/m.rs", ""),
        ];
        let got = extract(&files);
        assert!(got.unresolved.is_empty(), "{:?}", got.unresolved);
        assert!(edges(&got).contains(&("a/src/user.rs", "b/src/m.rs")));
    }

    #[test]
    fn test_alias_cycles_terminate() {
        let got = extract(&[
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "use self::b as a;\nuse self::a as b;\nuse crate::a::x::Y;"),
        ]);
        assert!(edges(&got).is_empty());
    }

    #[test]
    fn test_cfg_alternatives_for_one_module_keep_the_first_file() {
        let files = [
            ("Cargo.toml", CARGO),
            (
                "src/lib.rs",
                "#[cfg(unix)]\n#[path = \"unix.rs\"]\nmod sys;\n#[cfg(windows)]\n#[path = \"win.rs\"]\nmod sys;\nmod user;",
            ),
            ("src/unix.rs", ""),
            ("src/win.rs", ""),
            ("src/user.rs", "use crate::sys::f;"),
        ];
        let got = extract(&files);
        assert!(edges(&got).contains(&("src/user.rs", "src/unix.rs")));
        assert!(!edges(&got).contains(&("src/user.rs", "src/win.rs")));
    }

    #[test]
    fn test_target_directories_are_skipped_only_beside_a_manifest() {
        let files = [
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "mod target;"),
            ("src/target/mod.rs", "pub fn real() {}"),
            ("target/debug/build/gen.rs", "pub fn generated() {}"),
        ];
        let got = extract(&files);
        assert_eq!(got.modules, ["src/lib.rs", "src/target/mod.rs"]);
        let skipped: Vec<(&str, SkipReason)> = got.skipped.iter().map(|s| (s.path.as_str(), s.reason)).collect();
        assert_eq!(skipped, [("target/debug/build/gen.rs", SkipReason::CargoTarget)]);
    }

    #[test]
    fn test_build_script_follows_package_build() {
        let cases = [
            ("default", "[package]\nname = \"p\"\n", "build.rs", SkipReason::BuildScript),
            ("custom path", "[package]\nname = \"p\"\nbuild = \"tools/b.rs\"\n", "tools/b.rs", SkipReason::BuildScript),
        ];
        for (name, manifest, script, reason) in cases {
            let got = extract(&[("Cargo.toml", manifest), ("src/lib.rs", ""), (script, "fn main() {}")]);
            assert_eq!(
                got.skipped.iter().map(|s| (s.path.as_str(), s.reason)).collect::<Vec<_>>(),
                [(script, reason)],
                "{name}"
            );
        }
        let got = extract(&[
            ("Cargo.toml", "[package]\nname = \"p\"\nbuild = false\n"),
            ("src/lib.rs", ""),
            ("build.rs", ""),
        ]);
        assert_eq!(got.modules, ["src/lib.rs"]);
        assert_eq!(
            got.skipped.iter().map(|s| (s.path.as_str(), s.reason)).collect::<Vec<_>>(),
            [("build.rs", SkipReason::NotInModuleTree)]
        );
    }

    #[test]
    fn test_missing_modules_in_different_inline_modules_are_both_reported() {
        let got = extract(&[("Cargo.toml", CARGO), ("src/lib.rs", "mod a { mod x; }\nmod b { mod x; }\nmod x;")]);
        assert_eq!(unresolved(&got), ["a::x", "b::x", "x"]);
    }

    #[test]
    fn test_workspace_warning_for_a_bad_member_comes_through_the_extractor() {
        let (_, warnings) = extract_with_warnings(&[("Cargo.toml", "[workspace]\nmembers = [\"nope\"]\n")]);
        assert_eq!(warnings.len(), 1);
    }
}
