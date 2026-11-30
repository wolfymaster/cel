use std::collections::{BTreeMap, BTreeSet};

use tree_sitter::{Node, Parser};

use crate::error::Error;
use crate::extraction::{
    Extraction, Extractor, ImportEdge, SkipReason, SkippedPath, Snapshot, Symbol, SymbolKind, UnresolvedImport,
};
use crate::hashing::hash64;
use crate::hunks::LineRange;
use crate::resolve::{Resolution, ResolveConfig};

/// Name given to a default export; it has no identifier of its own.
/// Declaration files describe code that lives elsewhere, so they are never modules.
const DECLARATION_SUFFIX: &str = ".d.ts";

/// Source file extensions the extractor lists; `LanguageSpec` for TypeScript declares the same.
pub(crate) const TYPESCRIPT_EXTENSIONS: [&str; 2] = [".ts", ".tsx"];

const DEFAULT_EXPORT_NAME: &str = "default";

/// Extractor for TypeScript (`.ts` and `.tsx`) backed by the tree-sitter grammars.
///
/// Limits: only top-level exports become symbols; destructured `export const { a } = x` is
/// skipped; dynamic `import()` and `require()` are not edges; `declare module "x"` is ignored.
/// Re-exports (`export ... from`) add import edges but no symbols, since the declaration lives
/// in another module.
#[derive(Clone, Debug, Default)]
pub struct TypeScriptExtractor {
    config: ResolveConfig,
}

impl TypeScriptExtractor {
    pub fn new(config: ResolveConfig) -> Self {
        Self { config }
    }
}

/// A piece of text found in a source file, with the 1-based line it starts on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Located {
    pub text: String,
    pub line: usize,
}

/// The import specifiers and string literals of one TypeScript file, in source order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceScan {
    /// Specifiers as written, from `import`, `export ... from`, `import x = require()`, dynamic
    /// `import()` and `require()` with a string argument.
    pub imports: Vec<Located>,
    /// Quoted string literals that are not import specifiers. Template strings are not included.
    pub strings: Vec<Located>,
    pub has_errors: bool,
}

/// Reads every import specifier and string literal of a `.ts` or `.tsx` file. Unlike the
/// extractor, which keeps only imports that land on project files, this keeps the specifier text
/// of every import, so a rule can see `@nestjs/core`. A file with syntax errors is read best
/// effort and flagged.
pub fn scan_typescript(path: &str, text: &str) -> Result<SourceScan, Error> {
    let mut parser = Parser::new();
    let language = if path.ends_with(".tsx") {
        tree_sitter_typescript::LANGUAGE_TSX
    } else {
        tree_sitter_typescript::LANGUAGE_TYPESCRIPT
    };
    parser.set_language(&language.into())?;
    let tree = parser.parse(text, None).ok_or_else(|| Error::ParseAborted { path: path.to_string() })?;
    let src = text.as_bytes();
    let mut scan = SourceScan { has_errors: tree.root_node().has_error(), ..SourceScan::default() };
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let mut cursor = node.walk();
        let children: Vec<Node> = node.children(&mut cursor).collect();
        stack.extend(children.into_iter().rev());
        if node.kind() == "string" {
            let located = Located { text: unquote(&text_of(node, src)), line: node.start_position().row + 1 };
            if is_specifier(node, src) {
                scan.imports.push(located);
            } else {
                scan.strings.push(located);
            }
        }
    }
    Ok(scan)
}

fn unquote(raw: &str) -> String {
    raw.trim_matches(|c| c == '"' || c == '\'' || c == '`').to_string()
}

/// Whether a string node is the module specifier of an import, a re-export, `require()` or
/// dynamic `import()`.
fn is_specifier(string: Node, src: &[u8]) -> bool {
    let Some(parent) = string.parent() else {
        return false;
    };
    match parent.kind() {
        "import_statement" | "export_statement" | "import_require_clause" => true,
        "arguments" => parent.parent().is_some_and(|call| {
            call.kind() == "call_expression"
                && call.child_by_field_name("function").is_some_and(|function| {
                    function.kind() == "import"
                        || (function.kind() == "identifier" && text_of(function, src) == "require")
                })
                && parent.named_child(0) == Some(string)
        }),
        _ => false,
    }
}

struct ModuleFacts {
    symbols: Vec<Symbol>,
    specifiers: Vec<String>,
    has_errors: bool,
}

impl Extractor for TypeScriptExtractor {
    fn extract(&self, snapshot: &Snapshot) -> Result<Extraction, Error> {
        let mut ts = Parser::new();
        ts.set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())?;
        let mut tsx = Parser::new();
        tsx.set_language(&tree_sitter_typescript::LANGUAGE_TSX.into())?;

        let mut out = Extraction::default();
        let mut files = BTreeSet::new();
        for path in snapshot.keys().filter(|p| TYPESCRIPT_EXTENSIONS.iter().any(|ext| p.ends_with(ext))) {
            if path.contains('#') {
                out.skipped.push(SkippedPath { path: path.clone(), reason: SkipReason::ReservedCharacter });
            } else {
                files.insert(path.clone());
            }
        }
        let modules: Vec<String> = files.iter().filter(|p| !p.ends_with(DECLARATION_SUFFIX)).cloned().collect();
        for path in &modules {
            // Every module path is a key of `snapshot`, so the lookup cannot miss.
            let text = &snapshot[path];
            let parser = if path.ends_with(".tsx") { &mut tsx } else { &mut ts };
            let facts = module_facts(parser, path, text)?;
            if facts.has_errors {
                out.syntax_errors.push(path.clone());
            }
            out.symbols.extend(facts.symbols);
            let mut targets = BTreeSet::new();
            for specifier in facts.specifiers {
                match self.config.resolve(&files, path, &specifier) {
                    Resolution::Module(to) => {
                        targets.insert(to);
                    }
                    Resolution::External => {}
                    Resolution::Unresolved(reason) => {
                        out.unresolved.push(UnresolvedImport { from: path.clone(), specifier, reason });
                    }
                }
            }
            out.imports.extend(targets.into_iter().map(|to| ImportEdge { from: path.clone(), to }));
        }
        out.modules = modules;
        Ok(out)
    }
}

fn module_facts(parser: &mut Parser, path: &str, text: &str) -> Result<ModuleFacts, Error> {
    let tree = parser.parse(text, None).ok_or_else(|| Error::ParseAborted { path: path.to_string() })?;
    let root = tree.root_node();
    let src = text.as_bytes();

    let mut locals: BTreeMap<String, Declared> = BTreeMap::new();
    let mut exported: BTreeMap<String, Symbol> = BTreeMap::new();
    let mut specifiers = Vec::new();
    let mut cursor = root.walk();
    for node in root.named_children(&mut cursor) {
        match node.kind() {
            "import_statement" => specifiers.extend(source_specifier(node, src)),
            "export_statement" => {
                specifiers.extend(source_specifier(node, src));
                if node.child_by_field_name("source").is_some() {
                    continue;
                }
                collect_export(node, src, path, &mut exported);
            }
            _ => {
                for declared in declarations(node, src) {
                    locals.insert(declared.name.clone(), declared);
                }
            }
        }
    }
    // Locals are only known once the whole file is read; `export { a }` may precede `a`.
    let mut cursor = root.walk();
    for node in root.named_children(&mut cursor) {
        if node.kind() == "export_statement" && node.child_by_field_name("source").is_none() {
            collect_export_clause(node, src, path, &locals, &mut exported);
        }
    }
    Ok(ModuleFacts { symbols: exported.into_values().collect(), specifiers, has_errors: root.has_error() })
}

struct Declared {
    name: String,
    kind: SymbolKind,
    text: String,
    lines: LineRange,
}

/// The 1-based, inclusive lines a node spans.
pub(crate) fn lines_of(node: Node) -> LineRange {
    let line = |row: usize| u32::try_from(row).map_or(u32::MAX, |r| r.saturating_add(1));
    LineRange { start: line(node.start_position().row), end: line(node.end_position().row) }
}

/// Node text; `src` came from a `&str` and node ranges fall on char boundaries, so the UTF-8
/// check cannot fail.
fn text_of(node: Node, src: &[u8]) -> String {
    node.utf8_text(src).unwrap_or_default().to_string()
}

/// Declarations a statement introduces, looking through `declare`.
fn declarations(node: Node, src: &[u8]) -> Vec<Declared> {
    let simple = |kind: SymbolKind| {
        let name = node.child_by_field_name("name").filter(|n| n.kind() != "string").map(|n| text_of(n, src));
        name.map(|name| vec![Declared { name, kind, text: text_of(node, src), lines: lines_of(node) }])
            .unwrap_or_default()
    };
    match node.kind() {
        "function_declaration" | "generator_function_declaration" | "function_signature" => {
            simple(SymbolKind::Function)
        }
        "class_declaration" | "abstract_class_declaration" => simple(SymbolKind::Class),
        "interface_declaration" => simple(SymbolKind::Interface),
        "type_alias_declaration" => simple(SymbolKind::TypeAlias),
        "enum_declaration" => simple(SymbolKind::Enum),
        "internal_module" | "module" => simple(SymbolKind::Namespace),
        "lexical_declaration" | "variable_declaration" => {
            let mut cursor = node.walk();
            node.named_children(&mut cursor)
                .filter(|d| d.kind() == "variable_declarator")
                .filter_map(|d| {
                    let name = d.child_by_field_name("name").filter(|n| n.kind() == "identifier")?;
                    Some(Declared {
                        name: text_of(name, src),
                        kind: SymbolKind::Variable,
                        text: text_of(d, src),
                        lines: lines_of(d),
                    })
                })
                .collect()
        }
        "ambient_declaration" => {
            let mut cursor = node.walk();
            node.named_children(&mut cursor).flat_map(|inner| declarations(inner, src)).collect()
        }
        _ => Vec::new(),
    }
}

fn symbol(module: &str, name: &str, kind: SymbolKind, text: &str, own_name: &str, lines: LineRange) -> Symbol {
    Symbol {
        module: module.to_string(),
        name: name.to_string(),
        kind,
        body_hash: body_hash(text, own_name),
        file: None,
        local_name: None,
        lines: Some(lines),
    }
}

/// `export <declaration>` and `export default ...`; later declarations of a name replace earlier
/// ones, so an overloaded function is described by its implementation.
fn collect_export(node: Node, src: &[u8], module: &str, out: &mut BTreeMap<String, Symbol>) {
    let mut cursor = node.walk();
    let is_default = node.children(&mut cursor).any(|c| c.kind() == "default");
    if is_default {
        let body = node.child_by_field_name("declaration").or_else(|| node.child_by_field_name("value"));
        if let Some(body) = body {
            let declared = declarations(body, src);
            let own = declared.first().map_or(DEFAULT_EXPORT_NAME, |d| d.name.as_str());
            let kind = declared.first().map_or_else(|| default_kind(body), |d| d.kind);
            let local_name = declared
                .first()
                .map(|d| d.name.clone())
                .or_else(|| (body.kind() == "identifier").then(|| text_of(body, src)));
            let default = symbol(module, DEFAULT_EXPORT_NAME, kind, &text_of(body, src), own, lines_of(body));
            out.insert(DEFAULT_EXPORT_NAME.to_string(), Symbol { local_name, ..default });
        }
        return;
    }
    if let Some(decl) = node.child_by_field_name("declaration") {
        for d in declarations(decl, src) {
            out.insert(d.name.clone(), symbol(module, &d.name, d.kind, &d.text, &d.name, d.lines));
        }
    }
}

/// `export { a, b as c }` without a source: exports local declarations under their public name.
fn collect_export_clause(
    node: Node,
    src: &[u8],
    module: &str,
    locals: &BTreeMap<String, Declared>,
    out: &mut BTreeMap<String, Symbol>,
) {
    let mut cursor = node.walk();
    for clause in node.named_children(&mut cursor).filter(|c| c.kind() == "export_clause") {
        let mut inner = clause.walk();
        for spec in clause.named_children(&mut inner).filter(|s| s.kind() == "export_specifier") {
            let Some(local) = spec.child_by_field_name("name").map(|n| text_of(n, src)) else {
                continue;
            };
            let public = spec.child_by_field_name("alias").map_or_else(|| local.clone(), |a| text_of(a, src));
            // A name that is not declared here is an imported binding; its owner is elsewhere.
            if let Some(d) = locals.get(&local) {
                out.insert(public.clone(), symbol(module, &public, d.kind, &d.text, &d.name, d.lines));
            }
        }
    }
}

/// Kind of an unnamed default export, judged by its syntax.
fn default_kind(node: Node) -> SymbolKind {
    match node.kind() {
        "class" | "class_declaration" | "abstract_class_declaration" => SymbolKind::Class,
        "function_expression" | "function_declaration" | "generator_function" | "generator_function_declaration" => {
            SymbolKind::Function
        }
        _ => SymbolKind::DefaultValue,
    }
}

fn source_specifier(node: Node, src: &[u8]) -> Option<String> {
    let source = node.child_by_field_name("source")?;
    let raw = text_of(source, src);
    Some(raw.trim_matches(|c| c == '"' || c == '\'' || c == '`').to_string())
}

/// Hash (see `HASH_SCHEME`) of the declaration with whitespace collapsed and every whole-word occurrence of
/// `name` replaced by a placeholder.
pub(crate) fn body_hash(text: &str, name: &str) -> u64 {
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let mut normalized = String::with_capacity(text.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        if word == name {
            out.push_str("$N");
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    let mut pending_space = false;
    for c in text.trim().chars() {
        if is_word(c) {
            if pending_space {
                normalized.push(' ');
                pending_space = false;
            }
            word.push(c);
            continue;
        }
        flush(&mut word, &mut normalized);
        if c.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space {
                normalized.push(' ');
                pending_space = false;
            }
            normalized.push(c);
        }
    }
    flush(&mut word, &mut normalized);
    hash64(normalized.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolve::UnresolvedReason;

    fn extract(files: &[(&str, &str)]) -> Extraction {
        let snapshot: Snapshot = files.iter().map(|(p, t)| (p.to_string(), t.to_string())).collect();
        TypeScriptExtractor::new(ResolveConfig::default()).extract(&snapshot).unwrap()
    }

    fn symbols(source: &str) -> Vec<(String, SymbolKind)> {
        extract(&[("a.ts", source)]).symbols.into_iter().map(|s| (s.name, s.kind)).collect()
    }

    #[test]
    fn test_declaration_kinds() {
        let source = r#"
export function f(x: number): number { return x; }
export async function* g() {}
export class C {}
export abstract class A {}
export const k = 1, m = 2;
export let l = 3;
export var v = 4;
export type T = { a: number };
export interface I { a: number }
export enum E { A }
export namespace N { export const x = 1; }
export declare function d(): void;
function hidden() {}
const alsoHidden = 1;
"#;
        let got = symbols(source);
        let want = [
            ("A", SymbolKind::Class),
            ("C", SymbolKind::Class),
            ("E", SymbolKind::Enum),
            ("I", SymbolKind::Interface),
            ("N", SymbolKind::Namespace),
            ("T", SymbolKind::TypeAlias),
            ("d", SymbolKind::Function),
            ("f", SymbolKind::Function),
            ("g", SymbolKind::Function),
            ("k", SymbolKind::Variable),
            ("l", SymbolKind::Variable),
            ("m", SymbolKind::Variable),
            ("v", SymbolKind::Variable),
        ];
        let want: Vec<_> = want.iter().map(|(n, k)| (n.to_string(), *k)).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn test_default_exports() {
        let cases = [
            ("export default function foo() {}", Some(SymbolKind::Function)),
            ("export default class {}", Some(SymbolKind::Class)),
            ("export default 42;", Some(SymbolKind::DefaultValue)),
            ("const x = 1; export default x;", Some(SymbolKind::DefaultValue)),
            ("export const notDefault = 1;", None),
        ];
        for (source, want) in cases {
            let got = extract(&[("a.ts", source)])
                .symbols
                .into_iter()
                .find(|s| s.name == DEFAULT_EXPORT_NAME)
                .map(|s| s.kind);
            assert_eq!(got, want, "{source}");
        }
    }

    #[test]
    fn test_symbols_record_the_lines_they_span() {
        let source = "export function a() {}\n\nexport class B {\n  m() {}\n}\nexport const c = 1,\n  d = 2;\n";
        let got: Vec<(String, u32, u32)> = extract(&[("a.ts", source)])
            .symbols
            .iter()
            .map(|s| {
                let lines = s.lines.expect("every extracted symbol has lines");
                (s.name.clone(), lines.start, lines.end)
            })
            .collect();
        let want = [("B", 3, 5), ("a", 1, 1), ("c", 6, 6), ("d", 7, 7)];
        let want: Vec<_> = want.iter().map(|(n, s, e)| (n.to_string(), *s, *e)).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn test_symbol_lines_do_not_change_the_body_hash() {
        let hashes =
            |source: &str| -> Vec<u64> { extract(&[("a.ts", source)]).symbols.iter().map(|s| s.body_hash).collect() };
        assert_eq!(hashes("export function f() {}\n"), hashes("\n\n\nexport function f() {}\n"));
    }

    #[test]
    fn test_default_exports_record_their_local_name() {
        let cases = [
            ("export default class Foo {}", Some("Foo")),
            ("export default function bar() {}", Some("bar")),
            ("export default abstract class Baz {}", Some("Baz")),
            ("const x = 1; export default x;", Some("x")),
            ("export default class {}", None),
            ("export default () => 1;", None),
            ("export default { a: 1 };", None),
            ("export default 42;", None),
            ("export class Named {}", None),
        ];
        for (source, want) in cases {
            let symbols = extract(&[("a.ts", source)]).symbols;
            let default = symbols.iter().find(|s| s.name == DEFAULT_EXPORT_NAME);
            let got = default.map(|s| s.local_name.as_deref());
            assert_eq!(got.unwrap_or(None), want, "{source}");
            assert!(symbols.iter().all(|s| s.name == DEFAULT_EXPORT_NAME || s.local_name.is_none()), "{source}");
            if let (Some(default), Some(local)) = (default, want) {
                assert!(default.answers_to(local) && default.answers_to("default"), "{source}");
                assert!(!default.answers_to("other"), "{source}");
            }
        }
    }

    #[test]
    fn test_default_export_local_name_does_not_change_the_hash() {
        let named = extract(&[("a.ts", "export default class Foo { a = 1 }")]).symbols;
        let renamed = extract(&[("a.ts", "export default class Bar { a = 1 }")]).symbols;
        assert_eq!(named[0].body_hash, renamed[0].body_hash);
    }

    #[test]
    fn test_export_clause_exports_local_declarations_only() {
        let source = r#"
import { imported } from "./b";
export { late, local as renamed, imported };
const local = 1;
function late() {}
"#;
        let got: Vec<_> = symbols(source).into_iter().map(|(n, _)| n).collect();
        assert_eq!(got, ["late", "renamed"]);
    }

    #[test]
    fn test_overloads_keep_the_implementation() {
        let source = "export function f(a: string): string;\nexport function f(a: number): number;\nexport function f(a: any): any { return a + 1; }\n";
        let hashes = extract(&[("a.ts", source)]).symbols;
        assert_eq!(hashes.len(), 1);
        assert_eq!(hashes[0].body_hash, body_hash("function f(a: any): any { return a + 1; }", "f"));
    }

    #[test]
    fn test_reexports_give_edges_without_symbols() {
        let got = extract(&[
            ("a.ts", "export { x } from \"./b\";\nexport * from './c';\nexport * as ns from \"./d\";\n"),
            ("b.ts", "export const x = 1;"),
            ("c.ts", "export const y = 1;"),
            ("d.ts", "export const z = 1;"),
        ]);
        assert!(got.symbols.iter().all(|s| s.module != "a.ts"));
        let to: Vec<_> = got.imports.iter().filter(|e| e.from == "a.ts").map(|e| e.to.as_str()).collect();
        assert_eq!(to, ["b.ts", "c.ts", "d.ts"]);
    }

    #[test]
    fn test_imports_resolved_external_and_unresolved() {
        let got = extract(&[
            (
                "src/a.ts",
                "import type { T } from \"./b\";\nimport b2 from \"./b\";\nimport \"./side\";\nimport react from \"react\";\nimport { n } from \"./nope\";\n",
            ),
            ("src/b.ts", "export type T = 1;"),
            ("src/side.ts", ""),
        ]);
        assert_eq!(
            got.imports,
            [
                ImportEdge { from: "src/a.ts".into(), to: "src/b.ts".into() },
                ImportEdge { from: "src/a.ts".into(), to: "src/side.ts".into() }
            ]
        );
        assert_eq!(
            got.unresolved,
            [UnresolvedImport {
                from: "src/a.ts".into(),
                specifier: "./nope".into(),
                reason: UnresolvedReason::NotFound
            }]
        );
    }

    #[test]
    fn test_tsx_and_syntax_errors() {
        let got = extract(&[("ok.tsx", "export const A = () => <div />;"), ("bad.ts", "export function (((")]);
        assert_eq!(got.syntax_errors, ["bad.ts"]);
        assert!(got.symbols.iter().any(|s| s.module == "ok.tsx" && s.name == "A"));
    }

    #[test]
    fn test_path_with_hash_is_skipped_and_reported() {
        let got = extract(&[("a#b.ts", "export const x = 1;"), ("ok.ts", "import { x } from \"./a#b\";")]);
        assert_eq!(got.modules, ["ok.ts"]);
        assert_eq!(got.skipped, [SkippedPath { path: "a#b.ts".into(), reason: SkipReason::ReservedCharacter }]);
        assert_eq!(got.unresolved.len(), 1);
    }

    #[test]
    fn test_declaration_files_are_not_modules() {
        let got = extract(&[
            ("a.ts", "import { t } from \"./types\";\nexport const x = 1;"),
            ("types.d.ts", "export type t = number;"),
        ]);
        assert_eq!(got.modules, ["a.ts"]);
        assert!(got.symbols.iter().all(|s| s.module == "a.ts"));
        assert!(got.imports.is_empty());
        assert_eq!(
            got.unresolved,
            [UnresolvedImport {
                from: "a.ts".into(),
                specifier: "./types".into(),
                reason: UnresolvedReason::DeclarationOnly
            }]
        );
    }

    #[test]
    fn test_scan_typescript_table() {
        // (source, import specifiers, string literals)
        let cases: [(&str, &[&str], &[&str]); 9] = [
            ("import a from \"@nestjs/core\";", &["@nestjs/core"], &[]),
            ("import type { T } from './t';", &["./t"], &[]),
            ("export * from \"./re\";\nexport { x } from \"./re2\";", &["./re", "./re2"], &[]),
            ("import fs = require(\"node:fs\");", &["node:fs"], &[]),
            ("const m = await import(\"./lazy\"); const r = require('lib');", &["./lazy", "lib"], &[]),
            ("const p = \"stream:read\"; f('a', \"b\");", &[], &["stream:read", "a", "b"]),
            ("require(name); require(\"x\", \"not-a-spec\");", &["x"], &["not-a-spec"]),
            ("const t = `tpl ${x}`; other(\"q\");", &[], &["q"]),
            ("// import a from \"nope\";\nconst s = 1;", &[], &[]),
        ];
        for (source, imports, strings) in cases {
            let scan = scan_typescript("a.ts", source).unwrap();
            let got_imports: Vec<&str> = scan.imports.iter().map(|l| l.text.as_str()).collect();
            let got_strings: Vec<&str> = scan.strings.iter().map(|l| l.text.as_str()).collect();
            assert_eq!((got_imports.as_slice(), got_strings.as_slice()), (imports, strings), "{source}");
            assert!(!scan.has_errors, "{source}");
        }
    }

    #[test]
    fn test_scan_typescript_lines_tsx_and_syntax_errors() {
        let scan =
            scan_typescript("a.tsx", "const a = 1;\nimport b from \"b\";\nconst c = <div>{\"lit\"}</div>;").unwrap();
        assert_eq!(scan.imports, [Located { text: "b".into(), line: 2 }]);
        assert_eq!(scan.strings, [Located { text: "lit".into(), line: 3 }]);
        let broken = scan_typescript("a.ts", "import a from \"kept\";\nconst = = ;").unwrap();
        assert!(broken.has_errors);
        assert_eq!(broken.imports.len(), 1);
    }

    #[test]
    fn test_body_hash_table() {
        let same = [
            ("function a(x) { return x; }", "a", "function b(x) {\n  return x;\n}", "b"),
            ("function a() { a(); }", "a", "function zed() { zed(); }", "zed"),
        ];
        for (t1, n1, t2, n2) in same {
            assert_eq!(body_hash(t1, n1), body_hash(t2, n2), "{t1}");
        }
        let differ = [
            ("function a(x) { return x; }", "a", "function a(x) { return x + 1; }", "a"),
            ("function a(x) { return x; }", "a", "function a(y) { return y; }", "a"),
            ("function a() { ab(); }", "a", "function a() { zz(); }", "a"),
        ];
        for (t1, n1, t2, n2) in differ {
            assert_ne!(body_hash(t1, n1), body_hash(t2, n2), "{t1}");
        }
    }
}
