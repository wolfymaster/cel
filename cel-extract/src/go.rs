use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use tree_sitter::{Node, Parser};

use crate::error::Error;
use crate::extraction::{
    DuplicateSymbol, Extraction, Extractor, ImportEdge, SkipReason, SkippedPath, Snapshot, Symbol, SymbolKind,
    UnresolvedImport,
};
use crate::hunks::LineRange;
use crate::language::ConfigWarning;
use crate::resolve::{Resolution, UnresolvedReason};
use crate::treesitter::{body_hash, lines_of};

/// Source file extensions the extractor lists; the `LanguageSpec` for Go declares the same.
pub(crate) const GO_EXTENSIONS: [&str; 1] = [".go"];

/// Name of the manifest that declares a Go module path.
pub(crate) const GO_MOD: &str = "go.mod";

/// Go's build tool ignores files with this suffix when building a package.
pub(crate) const TEST_SUFFIX: &str = "_test.go";

/// The module key of the package that sits in the repository root. A module key is never empty, and
/// `.` is how every Go tool names the current directory.
const ROOT_PACKAGE: &str = ".";

/// Directory name of copied third-party packages.
const VENDOR_DIR: &str = "vendor";

/// Directory name the Go tool never builds; holds fixtures for tests.
const TESTDATA_DIR: &str = "testdata";

const GENERATED_PREFIX: &str = "// Code generated ";
const GENERATED_SUFFIX: &str = " DO NOT EDIT.";

/// The `module` directive of a `go.mod` file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoMod {
    pub module: String,
}

impl FromStr for GoMod {
    type Err = Error;

    /// Reads the first `module` directive, in line form (`module path`) or block form
    /// (`module ( path )`). The path may be bare, `"quoted"` or backtick-quoted; `//` comments are
    /// ignored. Every other directive is skipped, since only the module path matters for imports.
    fn from_str(text: &str) -> Result<Self, Error> {
        let bad = |reason: &'static str, value: &str| Error::BadGoMod { reason, value: value.to_string() };
        let mut in_block = false;
        for line in text.trim_start_matches('\u{feff}').lines() {
            let line = strip_comment(line).trim();
            if line.is_empty() {
                continue;
            }
            if in_block {
                if line == ")" {
                    return Err(bad("empty module block", ""));
                }
                return unquote(line).map(|module| GoMod { module }).ok_or_else(|| bad("malformed module path", line));
            }
            let Some(rest) = line.strip_prefix("module") else {
                continue;
            };
            if !rest.starts_with(|c: char| c.is_whitespace() || c == '(') {
                continue;
            }
            let rest = rest.trim();
            if rest == "(" {
                in_block = true;
                continue;
            }
            return unquote(rest).map(|module| GoMod { module }).ok_or_else(|| bad("malformed module path", rest));
        }
        Err(bad(if in_block { "unterminated module block" } else { "no module directive" }, ""))
    }
}

/// `line` without a trailing `//` comment; `//` inside a quoted string is kept.
fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    for (i, c) in line.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '`' => quote = Some(c),
            None if line[i..].starts_with("//") => return &line[..i],
            None => {}
        }
    }
    line
}

/// A module path written bare, `"quoted"` or `` `quoted` ``; `None` when empty or malformed.
fn unquote(text: &str) -> Option<String> {
    let text = text.trim();
    let inner = ['"', '`'].iter().find_map(|q| text.strip_prefix(*q).and_then(|t| t.strip_suffix(*q))).unwrap_or(text);
    let malformed = inner.is_empty() || inner.contains(|c: char| c.is_whitespace() || c == '"' || c == '`');
    (!malformed).then(|| inner.to_string())
}

/// One `go.mod` of the repository.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ModRoot {
    /// Repo-relative directory holding the file; empty for the root.
    dir: String,
    /// The declared module path; `None` when the file could not be parsed.
    module: Option<String>,
}

/// Extractor for Go (`.go`) backed by the tree-sitter grammar. The module unit is the package: every
/// non-skipped `.go` file of a directory, keyed by the repo-relative directory (`.` for the root).
///
/// Symbols: exported (Unicode upper-case first letter) top-level functions, types (struct,
/// interface, and every other named type or alias as a type alias), consts and vars, and methods
/// named `Type.Method` when both are exported. Every symbol records its defining file, and
/// `Extraction::sources` maps each extracted file to its package.
///
/// Imports resolve through the `module` path of every `go.mod` in the snapshot: an import equal to a
/// module path, or below it, names the package in that directory when the nearest enclosing
/// `go.mod` of the directory is that module's. A directory with no extracted package is unresolved
/// (`PackageNotFound` when it has no `.go` file or another `go.mod` owns it, `PackageSkipped` when
/// all of its files were left out). Anything else (standard library, third-party, `import "C"`) is
/// external.
///
/// Skipped, and listed in `Extraction::skipped`: `_test.go` files; files whose header carries the
/// `// Code generated ... DO NOT EDIT.` marker; paths containing `#`; paths the Go tool ignores
/// (a `vendor` or `testdata` component, or a component starting with `_` or `.`; `go.mod` files
/// there own nothing); files without a package clause, which also do not vote on the package name;
/// and files whose `package` clause differs from the directory's most common one (ties go to the
/// alphabetically first name). The extractor applies these rules itself, so a snapshot read from
/// disk and one built from a git tree give the same result.
///
/// A name declared twice in one package keeps the first file in path order; the loser is recorded
/// in `Extraction::duplicates`, and the rest of its file is extracted normally.
///
/// Limits: build constraints (`//go:build`, file name suffixes such as `_linux.go`) are not
/// evaluated, so files for different platforms may collide as duplicates; `replace` directives and
/// `go.work` are not evaluated; import paths are read as written, so escapes in an interpreted
/// string (`"m/\x61"`) are not decoded; generic type parameters are dropped from receivers
/// (`Box[T].Get` is `Box.Get`); embedded fields and promoted methods are not symbols; a type
/// declared inside a function is not a symbol; cgo and dot, blank or aliased imports are read
/// like any import.
#[derive(Clone, Debug)]
pub struct GoExtractor {
    roots: Vec<ModRoot>,
}

impl GoExtractor {
    /// Builds the extractor from every `go.mod` in `snapshot`. A file that declares no usable
    /// module path becomes a warning; its directory still owns its subtree, so packages below it are
    /// never claimed by an outer module.
    pub fn from_snapshot(snapshot: &Snapshot) -> (Self, Vec<ConfigWarning>) {
        let mut roots = Vec::new();
        let mut warnings = Vec::new();
        for (path, text) in snapshot {
            let dir = match path.strip_suffix(GO_MOD) {
                Some("") => "",
                Some(prefix) if prefix.ends_with('/') => prefix.trim_end_matches('/'),
                _ => continue,
            };
            if ignored_by_go_tool(path).is_some() {
                continue;
            }
            let module = match text.parse::<GoMod>() {
                Ok(parsed) => Some(parsed.module),
                Err(e) => {
                    warnings.push(ConfigWarning { manifest: path.clone(), reason: e.to_string() });
                    None
                }
            };
            roots.push(ModRoot { dir: dir.to_string(), module });
        }
        (Self { roots }, warnings)
    }

    /// The module whose path is the longest prefix of `import`, with the rest of the import below it.
    fn owner<'a>(&self, import: &'a str) -> Option<(&ModRoot, &'a str)> {
        let mut best: Option<(&ModRoot, &str)> = None;
        for root in &self.roots {
            let Some(module) = root.module.as_deref() else {
                continue;
            };
            let rest =
                if import == module { Some("") } else { import.strip_prefix(module).and_then(|r| r.strip_prefix('/')) };
            let longer = best.is_none_or(|(held, _)| held.module.as_deref().map_or(0, str::len) < module.len());
            if let Some(rest) = rest.filter(|_| longer) {
                best = Some((root, rest));
            }
        }
        best
    }

    /// The directory of the nearest `go.mod` at or above `dir`.
    fn enclosing(&self, dir: &str) -> Option<&str> {
        self.roots
            .iter()
            .filter(|root| {
                root.dir.is_empty()
                    || dir == root.dir
                    || dir.strip_prefix(&root.dir).is_some_and(|r| r.starts_with('/'))
            })
            .map(|root| root.dir.as_str())
            .max_by_key(|d| d.len())
    }

    fn resolve(&self, import: &str, packages: &BTreeSet<String>, known: &BTreeSet<String>) -> Resolution {
        let Some((root, rest)) = self.owner(import) else {
            return Resolution::External;
        };
        let dir = match (root.dir.as_str(), rest) {
            ("", rest) => rest.to_string(),
            (dir, "") => dir.to_string(),
            (dir, rest) => format!("{dir}/{rest}"),
        };
        if self.enclosing(&dir) != Some(root.dir.as_str()) {
            return Resolution::Unresolved(UnresolvedReason::PackageNotFound);
        }
        if packages.contains(&dir) {
            Resolution::Module(package_key(&dir))
        } else if known.contains(&dir) {
            Resolution::Unresolved(UnresolvedReason::PackageSkipped)
        } else {
            Resolution::Unresolved(UnresolvedReason::PackageNotFound)
        }
    }
}

struct FileFacts {
    path: String,
    /// `None` when the file has no package clause.
    package: Option<String>,
    symbols: Vec<Symbol>,
    imports: Vec<String>,
    has_errors: bool,
    generated: bool,
}

/// Directory of a repo-relative file path; empty for the root.
fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn package_key(dir: &str) -> String {
    if dir.is_empty() { ROOT_PACKAGE.to_string() } else { dir.to_string() }
}

/// Why the Go tool ignores `path`, if it does: a `vendor` directory, a `testdata` directory, or a
/// directory or file whose name starts with `_` or `.`.
fn ignored_by_go_tool(path: &str) -> Option<SkipReason> {
    path.split('/').find_map(|part| {
        if part == VENDOR_DIR {
            Some(SkipReason::Vendored)
        } else if part == TESTDATA_DIR || part.starts_with(['_', '.']) {
            Some(SkipReason::IgnoredByGoTool)
        } else {
            None
        }
    })
}

fn skip(out: &mut Extraction, path: &str, reason: SkipReason) {
    out.skipped.push(SkippedPath { path: path.to_string(), reason });
}

impl Extractor for GoExtractor {
    fn extract(&self, snapshot: &Snapshot) -> Result<Extraction, Error> {
        let mut parser = Parser::new();
        parser.set_language(&tree_sitter_go::LANGUAGE.into())?;

        let mut out = Extraction::default();
        // Every directory holding a `.go` file, skipped or not: an import of one is never a typo.
        let mut known = BTreeSet::new();
        let mut by_dir: BTreeMap<&str, Vec<FileFacts>> = BTreeMap::new();
        for (path, text) in snapshot.iter().filter(|(p, _)| GO_EXTENSIONS.iter().any(|ext| p.ends_with(ext))) {
            if path.contains('#') {
                skip(&mut out, path, SkipReason::ReservedCharacter);
                continue;
            }
            if let Some(reason) = ignored_by_go_tool(path) {
                skip(&mut out, path, reason);
                continue;
            }
            let dir = dir_of(path);
            known.insert(dir.to_string());
            if path.ends_with(TEST_SUFFIX) {
                skip(&mut out, path, SkipReason::TestFile);
                continue;
            }
            let facts = file_facts(&mut parser, path, text, &package_key(dir))?;
            if facts.generated {
                skip(&mut out, path, SkipReason::Generated);
                continue;
            }
            by_dir.entry(dir).or_default().push(facts);
        }
        debug_assert!(by_dir.values().all(|files| !files.is_empty()));

        let mut imports_of: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for (dir, files) in by_dir {
            let key = package_key(dir);
            let Some(package) = dominant_package(&files) else {
                for file in &files {
                    skip(&mut out, &file.path, SkipReason::NoPackageClause);
                }
                continue;
            };
            let mut symbols: BTreeMap<String, Symbol> = BTreeMap::new();
            let mut imports = BTreeSet::new();
            let mut has_errors = false;
            for file in files {
                match file.package.as_deref() {
                    None => {
                        skip(&mut out, &file.path, SkipReason::NoPackageClause);
                        continue;
                    }
                    Some(name) if name != package => {
                        skip(&mut out, &file.path, SkipReason::MixedPackage);
                        continue;
                    }
                    Some(_) => {}
                }
                has_errors |= file.has_errors;
                out.sources.insert(file.path.clone(), key.clone());
                imports.extend(file.imports);
                for symbol in file.symbols {
                    match symbols.get(&symbol.name) {
                        Some(kept) => out.duplicates.push(DuplicateSymbol {
                            module: key.clone(),
                            name: symbol.name,
                            kept_file: kept.file.clone().unwrap_or_default(),
                            dropped_file: file.path.clone(),
                        }),
                        None => {
                            symbols.insert(symbol.name.clone(), symbol);
                        }
                    }
                }
            }
            if has_errors {
                out.syntax_errors.push(key.clone());
            }
            out.modules.push(key);
            out.symbols.extend(symbols.into_values());
            imports_of.insert(dir, imports);
        }

        let packages: BTreeSet<String> = imports_of.keys().map(|d| d.to_string()).collect();
        for (dir, imports) in imports_of {
            let from = package_key(dir);
            let mut targets = BTreeSet::new();
            for specifier in imports {
                match self.resolve(&specifier, &packages, &known) {
                    Resolution::Module(to) => {
                        if to != from {
                            targets.insert(to);
                        }
                    }
                    Resolution::External => {}
                    Resolution::Unresolved(reason) => {
                        out.unresolved.push(UnresolvedImport { from: from.clone(), specifier, reason });
                    }
                }
            }
            out.imports.extend(targets.into_iter().map(|to| ImportEdge { from: from.clone(), to }));
        }
        out.modules.sort();
        out.symbols.sort_by(|a, b| (&a.module, &a.name).cmp(&(&b.module, &b.name)));
        out.imports.sort();
        out.unresolved.sort_by(|a, b| (&a.from, &a.specifier).cmp(&(&b.from, &b.specifier)));
        out.duplicates
            .sort_by(|a, b| (&a.module, &a.name, &a.dropped_file).cmp(&(&b.module, &b.name, &b.dropped_file)));
        out.syntax_errors.sort();
        out.skipped.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }
}

/// The package name most files of a directory declare; ties go to the alphabetically first name.
/// Files without a package clause do not vote; `None` when no file has one.
fn dominant_package(files: &[FileFacts]) -> Option<String> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for name in files.iter().filter_map(|file| file.package.as_deref()) {
        *counts.entry(name).or_default() += 1;
    }
    counts.into_iter().max_by_key(|(name, count)| (*count, Reverse(*name))).map(|(name, _)| name.to_string())
}

fn file_facts(parser: &mut Parser, path: &str, text: &str, key: &str) -> Result<FileFacts, Error> {
    let tree = parser.parse(text, None).ok_or_else(|| Error::ParseAborted { path: path.to_string() })?;
    let root = tree.root_node();
    let src = text.as_bytes();
    let mut facts = FileFacts {
        path: path.to_string(),
        package: None,
        symbols: Vec::new(),
        imports: Vec::new(),
        has_errors: root.has_error(),
        generated: false,
    };
    let mut header_end = 0;
    let mut cursor = root.walk();
    for node in root.named_children(&mut cursor) {
        match node.kind() {
            "package_clause" => {
                facts.package = node.named_child(0).map(|n| text_of(n, src));
                header_end = node.start_byte();
            }
            "import_declaration" => collect_imports(node, src, &mut facts.imports),
            _ => {
                for (name, kind, own, decl, lines) in declarations(node, src) {
                    if is_exported(&name) {
                        facts.symbols.push(Symbol {
                            module: key.to_string(),
                            name,
                            kind,
                            file: Some(path.to_string()),
                            body_hash: body_hash(&decl, &own),
                            local_name: None,
                            lines: Some(lines),
                        });
                    }
                }
            }
        }
    }
    facts.generated = text[..header_end].lines().any(is_generated_marker);
    Ok(facts)
}

/// Go's convention for machine-written files: a whole header line `// Code generated ... DO NOT EDIT.`
fn is_generated_marker(line: &str) -> bool {
    line.len() >= GENERATED_PREFIX.len() + GENERATED_SUFFIX.len()
        && line.starts_with(GENERATED_PREFIX)
        && line.ends_with(GENERATED_SUFFIX)
}

/// An identifier is exported when it starts with a Unicode upper-case letter.
fn is_exported(name: &str) -> bool {
    name.chars().next().is_some_and(char::is_uppercase)
}

fn text_of(node: Node, src: &[u8]) -> String {
    node.utf8_text(src).unwrap_or_default().to_string()
}

fn collect_imports(node: Node, src: &[u8], out: &mut Vec<String>) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "import_spec" => {
                if let Some(path) = child.child_by_field_name("path") {
                    let raw = text_of(path, src);
                    out.push(raw.trim_matches(|c| c == '"' || c == '`').to_string());
                }
            }
            "import_spec_list" => collect_imports(child, src, out),
            _ => {}
        }
    }
}

/// A declared name with its kind, the name masked when hashing, and the text hashed.
type Declared = (String, SymbolKind, String, String, LineRange);

/// What a top-level node declares; methods on unexported types and `_` are left out here, other
/// unexported names are filtered by the caller.
fn declarations(node: Node, src: &[u8]) -> Vec<Declared> {
    let field = |n: Node, name: &str| n.child_by_field_name(name).map(|f| text_of(f, src));
    match node.kind() {
        "function_declaration" => field(node, "name")
            .map(|name| vec![(name.clone(), SymbolKind::Function, name, text_of(node, src), lines_of(node))])
            .unwrap_or_default(),
        "method_declaration" => {
            let receiver = node.child_by_field_name("receiver").and_then(|r| receiver_type(r, src));
            match (receiver, field(node, "name")) {
                (Some(ty), Some(name)) if is_exported(&ty) && is_exported(&name) => {
                    vec![(format!("{ty}.{name}"), SymbolKind::Method, name, text_of(node, src), lines_of(node))]
                }
                _ => Vec::new(),
            }
        }
        "type_declaration" => {
            let mut cursor = node.walk();
            node.named_children(&mut cursor)
                .filter(|spec| matches!(spec.kind(), "type_spec" | "type_alias"))
                .filter_map(|spec| {
                    let name = field(spec, "name")?;
                    let kind = match spec.child_by_field_name("type").map(|t| t.kind()) {
                        Some("struct_type") if spec.kind() == "type_spec" => SymbolKind::Struct,
                        Some("interface_type") if spec.kind() == "type_spec" => SymbolKind::Interface,
                        _ => SymbolKind::TypeAlias,
                    };
                    Some((name.clone(), kind, name, text_of(spec, src), lines_of(spec)))
                })
                .collect()
        }
        "const_declaration" => value_specs(node, "const_spec", SymbolKind::Const, src),
        "var_declaration" => value_specs(node, "var_spec", SymbolKind::Variable, src),
        _ => Vec::new(),
    }
}

/// Every name of every `spec_kind` spec of a const or var declaration, grouped or not.
///
/// A const spec without a type or value repeats the previous spec's type and expression (`B` in
/// `const ( A = iota; B )`). Its hash text spells that expression out, with the spec's position in
/// the group because `iota` is the position, so editing the expression changes every const that
/// repeats it.
fn value_specs(node: Node, spec_kind: &str, kind: SymbolKind, src: &[u8]) -> Vec<Declared> {
    let mut out = Vec::new();
    let mut cursor = node.walk();
    let mut inherited: Option<String> = None;
    let mut position = 0;
    for child in node.named_children(&mut cursor) {
        let mut inner = child.walk();
        let specs: Vec<Node> = if child.kind() == spec_kind {
            vec![child]
        } else {
            child.named_children(&mut inner).filter(|n| n.kind() == spec_kind).collect()
        };
        for spec in specs {
            let mut text = text_of(spec, src);
            let typed = spec.child_by_field_name("type").map(|t| text_of(t, src));
            let valued = spec.child_by_field_name("value").map(|v| text_of(v, src));
            if typed.is_none() && valued.is_none() {
                if let Some(previous) = &inherited {
                    text = format!("{text} {previous} @{position}");
                }
            } else {
                inherited = Some(format!("{} = {}", typed.unwrap_or_default(), valued.unwrap_or_default()));
            }
            position += 1;
            let mut names = spec.walk();
            for name in spec.children_by_field_name("name", &mut names) {
                let name = text_of(name, src);
                if name != "_" {
                    out.push((name.clone(), kind, name, text.clone(), lines_of(spec)));
                }
            }
        }
    }
    out
}

/// The type name a receiver binds, without pointer and type parameters: `(s *Server[K])` is `Server`.
fn receiver_type(receiver: Node, src: &[u8]) -> Option<String> {
    let mut cursor = receiver.walk();
    let param = receiver.named_children(&mut cursor).find(|n| n.kind() == "parameter_declaration")?;
    let mut ty = param.child_by_field_name("type")?;
    loop {
        ty = match ty.kind() {
            "type_identifier" => return Some(text_of(ty, src)),
            "pointer_type" | "parenthesized_type" => ty.named_child(0)?,
            "generic_type" => ty.child_by_field_name("type")?,
            _ => return None,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Language;
    use crate::language::Registry;
    use crate::snapshot::read_snapshot;

    fn snapshot(files: &[(&str, &str)]) -> Snapshot {
        files.iter().map(|(p, t)| (p.to_string(), t.to_string())).collect()
    }

    fn run(files: &[(&str, &str)]) -> (Extraction, Vec<ConfigWarning>) {
        let snap = snapshot(files);
        let (extractor, warnings) = GoExtractor::from_snapshot(&snap);
        (extractor.extract(&snap).unwrap(), warnings)
    }

    fn extract(files: &[(&str, &str)]) -> Extraction {
        run(files).0
    }

    fn names(extraction: &Extraction) -> Vec<(String, SymbolKind)> {
        extraction.symbols.iter().map(|s| (s.name.clone(), s.kind)).collect()
    }

    fn sym(name: &str, kind: SymbolKind) -> (String, SymbolKind) {
        (name.to_string(), kind)
    }

    #[test]
    fn test_go_symbols_kinds_and_visibility_table() {
        use SymbolKind::*;
        let cases: Vec<(&str, Vec<(&str, SymbolKind)>)> = vec![
            ("func Run() {}\nfunc run() {}\nfunc init() {}", vec![("Run", Function)]),
            (
                "type S struct{ A int }\ntype i interface{}\ntype I interface{ M() }",
                vec![("I", Interface), ("S", Struct)],
            ),
            (
                "type N int\ntype A = string\ntype F func()\ntype M map[string]int",
                vec![("A", TypeAlias), ("F", TypeAlias), ("M", TypeAlias), ("N", TypeAlias)],
            ),
            ("type A = struct{}", vec![("A", TypeAlias)]),
            ("const C = 1\nconst c = 2\nvar V = 1\nvar v = 2", vec![("C", Const), ("V", Variable)]),
            ("const (\n\tA = iota\n\tB\n\t_\n\tc\n)", vec![("A", Const), ("B", Const)]),
            ("var (\n\tX, Y = 1, 2\n\tz int\n\t_ = 3\n)", vec![("X", Variable), ("Y", Variable)]),
            ("func \u{c9}t\u{e9}() {}\nfunc \u{e9}t\u{e9}() {}\nfunc \u{4e16}() {}", vec![("\u{c9}t\u{e9}", Function)]),
            ("func _() {}\nvar _ = 1", vec![]),
            (
                "type S struct{}\nfunc (s S) Val() {}\nfunc (s *S) Ptr() {}\nfunc (s S) hidden() {}",
                vec![("S", Struct), ("S.Ptr", Method), ("S.Val", Method)],
            ),
            (
                "type Box[T any] struct{}\nfunc (b *Box[T]) Get() T { var z T; return z }\nfunc (b Box[T]) Put(t T) {}",
                vec![("Box", Struct), ("Box.Get", Method), ("Box.Put", Method)],
            ),
            ("type s struct{}\nfunc (x s) Exported() {}", vec![]),
            ("type (\n\tA struct{}\n\tb struct{}\n\tC interface{}\n)", vec![("A", Struct), ("C", Interface)]),
            ("func f() {\n\ttype Inner struct{}\n\tvar Local = 1\n\t_ = Local\n}", vec![]),
        ];
        for (body, want) in cases {
            let got = extract(&[("a.go", &format!("package a\n{body}\n"))]);
            let mut want: Vec<_> = want.into_iter().map(|(n, k)| sym(n, k)).collect();
            let mut got = names(&got);
            want.sort();
            got.sort();
            assert_eq!(got, want, "{body}");
        }
    }

    #[test]
    fn test_go_symbol_records_defining_file_and_package() {
        let got = extract(&[("svc/a.go", "package svc\nfunc A() {}"), ("svc/b.go", "package svc\nfunc B() {}")]);
        assert_eq!(got.modules, ["svc"]);
        let files: Vec<_> =
            got.symbols.iter().map(|s| (s.name.as_str(), s.module.as_str(), s.file.as_deref())).collect();
        assert_eq!(files, [("A", "svc", Some("svc/a.go")), ("B", "svc", Some("svc/b.go"))]);
        assert_eq!(got.sources["svc/a.go"], "svc");
        assert_eq!(got.sources["svc/b.go"], "svc");
    }

    #[test]
    fn test_go_root_package_key_is_dot() {
        let got = extract(&[("main.go", "package main\nfunc Main() {}"), ("util/u.go", "package util\nfunc U() {}")]);
        assert_eq!(got.modules, [".", "util"]);
        assert_eq!(got.sources["main.go"], ".");
        assert_eq!(got.symbols[0].module, ".");
        assert_eq!(got.symbols[0].file.as_deref(), Some("main.go"));
    }

    #[test]
    fn test_go_body_hash_is_rename_invariant_and_edit_sensitive() {
        let hash = |text: &str| extract(&[("a.go", text)]).symbols[0].body_hash;
        assert_eq!(
            hash("package a\nfunc Foo(n int) int { if n == 0 { return 0 }; return Foo(n - 1) }"),
            hash("package a\nfunc Bar(n int) int {\n\tif n == 0 { return 0 };\n\treturn Bar(n - 1)\n}")
        );
        assert_ne!(hash("package a\nfunc Foo() int { return 1 }"), hash("package a\nfunc Foo() int { return 2 }"));
        assert_eq!(
            hash("package a\ntype T struct{}\nfunc (t T) Name() string { return \"x\" }"),
            hash("package a\ntype T struct{}\nfunc (t T) Name() string { return \"x\" }")
        );
        let methods = |m: &str| {
            extract(&[("a.go", &format!("package a\ntype T struct{{}}\nfunc (t T) {m}() int {{ return t.{m}() }}"))])
        };
        assert_eq!(methods("One").symbols[1].body_hash, methods("Two").symbols[1].body_hash);
    }

    #[test]
    fn test_go_grouped_spec_hash_ignores_grouping() {
        let single = extract(&[("a.go", "package a\nconst A = 1")]).symbols[0].body_hash;
        let grouped = extract(&[("a.go", "package a\nconst (\n\tA = 1\n)")]).symbols[0].body_hash;
        assert_eq!(single, grouped);
    }

    #[test]
    fn test_go_imports_resolution_table() {
        let go_mod = "module example.com/app\n\ngo 1.22\n";
        // (import, expected edge target, expected unresolved)
        let cases: [(&str, Option<&str>, bool); 12] = [
            ("fmt", None, false),
            ("github.com/other/lib", None, false),
            ("C", None, false),
            ("example.com/app/util", Some("util"), false),
            ("example.com/app/util/deep", Some("util/deep"), false),
            ("example.com/app/missing", None, true),
            ("example.com/app", Some("."), false),
            ("example.com/application/util", None, false),
            ("example.com/app/util/../util", None, true),
            ("example.com/app/gen", None, true),
            ("example.com/ap", None, false),
            ("example.com/app/third_party/x/pkg", None, true),
        ];
        for (import, edge, unresolved) in cases {
            let src = format!("package cmd\nimport \"{import}\"\nfunc U() {{}}");
            let got = extract(&[
                ("go.mod", go_mod),
                ("main.go", "package main\nimport _ \"x\"\n"),
                ("cmd/c.go", &src),
                ("util/u.go", "package util\nfunc U() {}"),
                ("util/deep/d.go", "package deep\nfunc D() {}"),
                ("gen/g.pb.go", "// Code generated by x. DO NOT EDIT.\npackage gen\nfunc G() {}"),
                ("third_party/x/go.mod", "module example.com/x\n"),
                ("third_party/x/pkg/p.go", "package pkg\nfunc P() {}"),
            ]);
            let edges: Vec<_> = got.imports.iter().filter(|e| e.from == "cmd").map(|e| e.to.as_str()).collect();
            assert_eq!(edges, edge.into_iter().collect::<Vec<_>>(), "{import}");
            let unres: Vec<_> = got.unresolved.iter().filter(|u| u.from == "cmd").collect();
            assert_eq!(unres.len(), usize::from(unresolved), "{import}");
            if unresolved {
                let want = if import.ends_with("/gen") {
                    UnresolvedReason::PackageSkipped
                } else {
                    UnresolvedReason::PackageNotFound
                };
                assert_eq!(unres[0].reason, want, "{import}");
                assert_eq!(unres[0].specifier, import);
            }
        }
    }

    #[test]
    fn test_go_import_forms_all_make_edges_without_self_or_duplicates() {
        let got = extract(&[
            ("go.mod", "module m\n"),
            ("a/a.go", "package a\nimport (\n\tx \"m/b\"\n\t. \"m/b\"\n\t_ \"m/c\"\n\t\"m/a\"\n)\nimport `m/b`\n"),
            ("a/a2.go", "package a\nimport \"m/b\"\n"),
            ("b/b.go", "package b"),
            ("c/c.go", "package c"),
        ]);
        let edges: Vec<_> = got.imports.iter().map(|e| (e.from.as_str(), e.to.as_str())).collect();
        assert_eq!(edges, [("a", "b"), ("a", "c")]);
        assert!(got.unresolved.is_empty());
    }

    #[test]
    fn test_go_cross_module_and_nested_module_resolution() {
        let got = extract(&[
            ("db/go.mod", "module github.com/o/r/db\n"),
            (
                "db/main.go",
                "package main\nimport (\n\t\"github.com/o/r/clients/db\"\n\t\"github.com/o/r/db/store\"\n\t\"github.com/o/r/db/third_party/x\"\n)\n",
            ),
            ("db/store/s.go", "package store"),
            ("shared/clients/golang/db/go.mod", "module github.com/o/r/clients/db\n"),
            ("shared/clients/golang/db/c.go", "package db"),
            ("db/third_party/x/go.mod", "module example.org/x\n"),
            ("db/third_party/x/x.go", "package x"),
        ]);
        let edges: Vec<_> = got.imports.iter().map(|e| (e.from.as_str(), e.to.as_str())).collect();
        assert_eq!(edges, [("db", "db/store"), ("db", "shared/clients/golang/db")]);
        assert_eq!(got.unresolved.len(), 1);
        assert_eq!(got.unresolved[0].specifier, "github.com/o/r/db/third_party/x");
        assert_eq!(got.unresolved[0].reason, UnresolvedReason::PackageNotFound);
    }

    #[test]
    fn test_go_nested_module_import_by_its_own_path_resolves() {
        let got = extract(&[
            ("go.mod", "module m\n"),
            ("a.go", "package m\nimport \"example.org/x\"\n"),
            ("vendored/x/go.mod", "module example.org/x\n"),
            ("vendored/x/x.go", "package x"),
        ]);
        assert_eq!(got.imports, [ImportEdge { from: ".".into(), to: "vendored/x".into() }]);
    }

    #[test]
    fn test_go_symbols_record_the_lines_they_span() {
        let source =
            "package a\n\nfunc F() {\n\treturn\n}\n\ntype T struct {\n\tX int\n}\n\nconst (\n\tA = 1\n\tB = 2\n)\n";
        let got: Vec<(String, u32, u32)> = extract(&[("a/a.go", source)])
            .symbols
            .iter()
            .map(|s| {
                let lines = s.lines.expect("every extracted symbol has lines");
                (s.name.clone(), lines.start, lines.end)
            })
            .collect();
        let want = [("A", 12, 12), ("B", 13, 13), ("F", 3, 5), ("T", 7, 9)];
        let want: Vec<_> = want.iter().map(|(n, s, e)| (n.to_string(), *s, *e)).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn test_go_files_outside_any_go_mod_still_extract() {
        let got = extract(&[("a/a.go", "package a\nimport \"b\"\nfunc A() {}")]);
        assert_eq!(got.modules, ["a"]);
        assert!(got.imports.is_empty());
        assert!(got.unresolved.is_empty());
    }

    #[test]
    fn test_go_broken_go_mod_warns_and_still_owns_its_subtree() {
        let (got, warnings) = run(&[
            ("go.mod", "module m\n"),
            ("a.go", "package m\nimport \"m/sub/pkg\"\n"),
            ("sub/go.mod", "go 1.22\n"),
            ("sub/pkg/p.go", "package pkg"),
        ]);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].manifest, "sub/go.mod");
        assert!(warnings[0].to_string().starts_with("ignoring sub/go.mod for import resolution: "));
        assert_eq!(got.modules, [".", "sub/pkg"]);
        assert_eq!(got.unresolved.len(), 1);
    }

    #[test]
    fn test_go_skips_are_reported() {
        let got = extract(&[
            ("a/a.go", "package a\nfunc A() {}"),
            ("a/a_test.go", "package a\nfunc TestA() {}"),
            ("a/ext_test.go", "package a_test\nfunc TestB() {}"),
            ("a/gen.go", "// Code generated by protoc-gen-go. DO NOT EDIT.\n\npackage a\nfunc Gen() {}"),
            ("a/not_gen.go", "package a\n// Code generated by hand. DO NOT EDIT.\nfunc NotGen() {}"),
            ("a/near.go", "// Code generated by x DO NOT EDIT\npackage a\nfunc Near() {}"),
            ("a#b/x.go", "package ab\nfunc X() {}"),
            ("g/only_gen.go", "// Code generated by x. DO NOT EDIT.\npackage g\nfunc G() {}"),
        ]);
        let skipped: Vec<_> = got.skipped.iter().map(|s| (s.path.as_str(), s.reason)).collect();
        assert_eq!(
            skipped,
            [
                ("a#b/x.go", SkipReason::ReservedCharacter),
                ("a/a_test.go", SkipReason::TestFile),
                ("a/ext_test.go", SkipReason::TestFile),
                ("a/gen.go", SkipReason::Generated),
                ("g/only_gen.go", SkipReason::Generated),
            ]
        );
        assert_eq!(got.modules, ["a"]);
        let found: Vec<_> = got.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(found, ["A", "Near", "NotGen"]);
    }

    #[test]
    fn test_go_package_with_only_skipped_files_is_unresolved_as_skipped() {
        let got = extract(&[
            ("go.mod", "module m\n"),
            ("a.go", "package m\nimport \"m/pb\"\n"),
            ("pb/pb.go", "// Code generated by x. DO NOT EDIT.\npackage pb\nfunc P() {}"),
        ]);
        assert!(got.imports.is_empty());
        assert_eq!(got.unresolved.len(), 1);
        assert_eq!(got.unresolved[0].specifier, "m/pb");
        assert_eq!(got.unresolved[0].reason, UnresolvedReason::PackageSkipped);
    }

    #[test]
    fn test_go_mixed_packages_keep_the_dominant_name_and_report_the_rest() {
        let got = extract(&[
            ("d/a.go", "package real\nfunc A() {}"),
            ("d/b.go", "package real\nfunc B() {}"),
            ("d/gen.go", "package main\nfunc Main() {}"),
            ("t/a.go", "package zed\nfunc Z() {}"),
            ("t/b.go", "package alpha\nfunc Al() {}"),
        ]);
        let skipped: Vec<_> = got.skipped.iter().map(|s| (s.path.as_str(), s.reason)).collect();
        assert_eq!(skipped, [("d/gen.go", SkipReason::MixedPackage), ("t/a.go", SkipReason::MixedPackage)]);
        assert!(!got.sources.contains_key("d/gen.go"));
        assert_eq!(got.sources["t/b.go"], "t");
        let found: Vec<_> = got.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(found, ["A", "B", "Al"]);
    }

    #[test]
    fn test_go_duplicate_names_keep_the_first_file_and_record_the_other() {
        let got = extract(&[
            ("p/a_linux.go", "package p\nfunc Open() int { return 1 }\ntype T struct{}\nfunc (T) M() {}"),
            ("p/a_windows.go", "package p\nfunc Open() int { return 2 }\nfunc (T) M() {}\nfunc Other() {}"),
        ]);
        let open: Vec<_> = got.symbols.iter().filter(|s| s.name == "Open").collect();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].file.as_deref(), Some("p/a_linux.go"));
        assert_eq!(got.symbols.iter().filter(|s| s.name == "T.M").count(), 1);
        assert!(got.symbols.iter().any(|s| s.name == "Other"));
        let dup = |name: &str| DuplicateSymbol {
            module: "p".into(),
            name: name.into(),
            kept_file: "p/a_linux.go".into(),
            dropped_file: "p/a_windows.go".into(),
        };
        assert_eq!(got.duplicates, [dup("Open"), dup("T.M")]);
        assert!(got.skipped.is_empty());
        assert_eq!(got.sources["p/a_windows.go"], "p");
    }

    #[test]
    fn test_go_file_without_package_clause_does_not_vote() {
        let got = extract(&[
            ("d/a.go", "package real\nfunc A() {}"),
            ("d/doc.go", ""),
            ("d/broken.go", "func B() {}\n"),
            ("e/only.go", ""),
            ("go.mod", "module m\n"),
            ("x.go", "package m\nimport \"m/e\"\n"),
        ]);
        assert_eq!(got.modules, [".", "d"]);
        assert_eq!(got.sources["d/a.go"], "d");
        let skipped: Vec<_> = got.skipped.iter().map(|s| (s.path.as_str(), s.reason)).collect();
        assert_eq!(
            skipped,
            [
                ("d/broken.go", SkipReason::NoPackageClause),
                ("d/doc.go", SkipReason::NoPackageClause),
                ("e/only.go", SkipReason::NoPackageClause),
            ]
        );
        assert_eq!(got.unresolved[0].reason, UnresolvedReason::PackageSkipped);
    }

    #[test]
    fn test_go_ignored_paths_are_reported_not_extracted() {
        let got = extract(&[
            ("a.go", "package a\nfunc A() {}"),
            ("vendor/x/x.go", "package x\nfunc X() {}"),
            ("sub/vendor/y.go", "package y"),
            ("testdata/t.go", "package t"),
            ("a/testdata/t.go", "package t"),
            ("_skip/s.go", "package s"),
            (".hidden/h.go", "package h"),
            ("_under.go", "package a"),
            (".dot.go", "package a"),
            ("vendor/x/go.mod", "module example.org/x\n"),
        ]);
        assert_eq!(got.modules, ["."]);
        let skipped: Vec<_> = got.skipped.iter().map(|s| (s.path.as_str(), s.reason)).collect();
        assert_eq!(
            skipped,
            [
                (".dot.go", SkipReason::IgnoredByGoTool),
                (".hidden/h.go", SkipReason::IgnoredByGoTool),
                ("_skip/s.go", SkipReason::IgnoredByGoTool),
                ("_under.go", SkipReason::IgnoredByGoTool),
                ("a/testdata/t.go", SkipReason::IgnoredByGoTool),
                ("sub/vendor/y.go", SkipReason::Vendored),
                ("testdata/t.go", SkipReason::IgnoredByGoTool),
                ("vendor/x/x.go", SkipReason::Vendored),
            ]
        );
    }

    #[test]
    fn test_go_vendored_go_mod_is_not_a_module_root() {
        let (got, warnings) = run(&[
            ("go.mod", "module m\n"),
            ("a.go", "package m\nimport \"example.org/x\"\n"),
            ("vendor/x/go.mod", "garbage"),
            ("vendor/x/x.go", "package x"),
        ]);
        assert!(warnings.is_empty());
        assert!(got.imports.is_empty());
    }

    #[test]
    fn test_go_const_repeating_an_expression_hashes_the_expression() {
        let hashes = |src: &str| -> BTreeMap<String, u64> {
            extract(&[("a.go", src)]).symbols.into_iter().map(|s| (s.name, s.body_hash)).collect()
        };
        let base = hashes("package a\nconst (\n\tA = iota\n\tB\n\tC\n)");
        let edited = hashes("package a\nconst (\n\tA = iota + 1\n\tB\n\tC\n)");
        assert_ne!(base["B"], edited["B"]);
        assert_ne!(base["A"], edited["A"]);
        assert_ne!(base["B"], base["C"]);
        let typed = hashes(
            "package a\ntype Kind int\ntype Mode int\nconst (\n\tKindA Kind = iota\n\tKindB\n)\nconst (\n\tModeX Mode = iota\n\tModeY\n)",
        );
        assert_ne!(typed["KindB"], typed["ModeY"]);
    }

    #[test]
    fn test_go_generated_marker_with_empty_generator_counts() {
        let got = extract(&[("a.go", "// Code generated  DO NOT EDIT.\npackage a\nfunc A() {}")]);
        assert_eq!(got.skipped[0].reason, SkipReason::Generated);
    }

    #[test]
    fn test_go_direct_output_is_sorted() {
        let got = extract(&[
            ("go.mod", "module m\n"),
            (
                "z.go",
                "package m\nimport \"m/b\"\nimport \"m/a\"\nimport \"m/y\"\nimport \"m/x\"\nfunc Z() {}\nfunc A() {}",
            ),
            ("a/a.go", "package a"),
            ("b/b.go", "package b"),
        ]);
        let sorted = |mut v: Vec<String>| {
            v.sort();
            v
        };
        let names: Vec<String> = got.symbols.iter().map(|s| s.name.clone()).collect();
        assert_eq!(names, sorted(names.clone()));
        let specs: Vec<String> = got.unresolved.iter().map(|u| u.specifier.clone()).collect();
        assert_eq!(specs, ["m/x", "m/y"]);
        let tos: Vec<_> = got.imports.iter().map(|e| e.to.as_str()).collect();
        assert_eq!(tos, ["a", "b"]);
    }

    #[test]
    fn test_go_syntax_error_flags_the_package_and_keeps_facts() {
        let got =
            extract(&[("ok/a.go", "package ok\nfunc A() {}"), ("bad/a.go", "package bad\nfunc B() {}\nfunc ( {\n")]);
        assert_eq!(got.syntax_errors, ["bad"]);
        assert_eq!(got.modules, ["bad", "ok"]);
        assert!(got.symbols.iter().any(|s| s.name == "B"));
    }

    #[test]
    fn test_go_extraction_is_deterministic_and_sorted() {
        let files = [
            ("go.mod", "module m\n"),
            ("z/z.go", "package z\nimport \"m/a\"\nimport \"m/nope\"\nfunc Z() {}\nfunc Y() {}"),
            ("a/a.go", "package a\nfunc A() {}"),
            ("a/b_test.go", "package a"),
        ];
        let first = extract(&files);
        let mut reversed = files;
        reversed.reverse();
        assert_eq!(first, extract(&reversed));
        assert_eq!(first.modules, ["a", "z"]);
        let names: Vec<_> = first.symbols.iter().map(|s| (s.module.as_str(), s.name.as_str())).collect();
        assert_eq!(names, [("a", "A"), ("z", "Y"), ("z", "Z")]);
    }

    #[test]
    fn test_go_mod_parse_table() {
        let ok = |text: &str| text.parse::<GoMod>().map(|m| m.module);
        let cases = [
            ("module example.com/a\n", "example.com/a"),
            ("module   example.com/a   \n", "example.com/a"),
            ("module example.com/a // trailing\n", "example.com/a"),
            ("// header\n\nmodule \"example.com/q\"\n", "example.com/q"),
            ("module `example.com/raw`\n", "example.com/raw"),
            ("module \"example.com/a//b\" // c\n", "example.com/a//b"),
            ("\u{feff}module example.com/bom\n", "example.com/bom"),
            ("go 1.22\nmodule example.com/later\nrequire x v1\n", "example.com/later"),
            ("module (\n\t// note\n\texample.com/block\n)\n", "example.com/block"),
            ("module\texample.com/tab\n", "example.com/tab"),
            ("module example.com/first\nmodule example.com/second\n", "example.com/first"),
            ("module example.com/crlf\r\ngo 1.22\r\n", "example.com/crlf"),
        ];
        for (text, want) in cases {
            assert_eq!(ok(text).unwrap(), want, "{text:?}");
        }
        for bad in [
            "",
            "go 1.22\n",
            "modulefoo\n",
            "module\n",
            "module \"\"\n",
            "module a b\n",
            "module \"unclosed\n",
            "module (\n",
            "module (\n\ta b\n)\n",
            "module (\n)\n",
            "module (\n\t// c\n)\n",
            "// module a\n",
        ] {
            assert!(matches!(ok(bad), Err(Error::BadGoMod { .. })), "{bad:?}");
        }
    }

    #[test]
    fn test_go_on_disk_fixture_extracts_through_the_registry() {
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: &str, text: &str| {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("go.mod", "module example.com/fx\n\ngo 1.22\n");
        write(
            "main.go",
            "package main\n\nimport (\n\t\"fmt\"\n\n\t\"example.com/fx/store\"\n)\n\nfunc Main() { fmt.Println(store.Get()) }\n",
        );
        write("store/store.go", "package store\n\nfunc Get() string { return \"\" }\n");
        write("store/store_test.go", "package store\n");
        write("vendor/x/x.go", "package x\nfunc X() {}\n");
        write("testdata/t.go", "package t\n");
        let registry = Registry::standard();
        let spec = registry.spec(Language::Go).unwrap();
        let read = read_snapshot(dir.path(), &[spec]).unwrap();
        let got = registry.extract(&read.snapshot).unwrap();
        assert!(got.warnings.is_empty());
        assert_eq!(got.extraction.modules, [".", "store"]);
        assert_eq!(got.extraction.imports, [ImportEdge { from: ".".into(), to: "store".into() }]);
        assert_eq!(got.extraction.sources["store/store.go"], "store");
        let skipped: Vec<_> = got.extraction.skipped.iter().map(|s| (s.path.as_str(), s.reason)).collect();
        assert_eq!(
            skipped,
            [
                ("store/store_test.go", SkipReason::TestFile),
                ("testdata/t.go", SkipReason::IgnoredByGoTool),
                ("vendor/x/x.go", SkipReason::Vendored),
            ]
        );
    }
}
