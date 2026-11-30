use std::collections::BTreeSet;

use tree_sitter::{Node, Parser};

use crate::error::Error;
use crate::extraction::{Symbol, SymbolKind};
use crate::treesitter::{body_hash, lines_of};

/// Suffix of a macro's symbol name (`vec2!`): macros live in their own namespace, so the suffix
/// keeps `name!` apart from a function or module called `name`.
const MACRO_SUFFIX: &str = "!";
/// Suffix added to a value (function, const, static) whose name a type or module in the same file
/// also uses (`json()` beside `pub mod json`), so both keep a distinct element key.
const VALUE_CLASH_SUFFIX: &str = "()";

/// A `mod x;` declaration: the module lives in another file. `inline` names the inline modules
/// (relative to the declaring file) that enclose the declaration.
#[derive(Debug)]
pub(super) struct ModDecl {
    pub inline: Vec<String>,
    pub name: String,
    pub path_attr: Option<String>,
}

impl ModDecl {
    /// The declaration as a path, for reports (`outer::inner::x`).
    pub fn specifier(&self) -> String {
        self.inline.iter().chain([&self.name]).map(String::as_str).collect::<Vec<_>>().join("::")
    }
}

/// One path a `use` or `extern crate` brings in, with groups flattened (`use a::{b, c::*}` gives
/// `a::b` and `a::c` with `glob`). `inline` is the enclosing inline modules, as for `ModDecl`.
/// `bound` is the name the path introduces into the module's scope (the `as` alias, else the last
/// segment); `None` for globs and `as _`.
#[derive(Debug)]
pub(super) struct UseRef {
    pub inline: Vec<String>,
    pub segments: Vec<String>,
    pub glob: bool,
    pub bound: Option<String>,
}

impl UseRef {
    /// The path as written, for reports.
    pub fn specifier(&self) -> String {
        let path = self.segments.join("::");
        if self.glob { format!("{path}::*") } else { path }
    }
}

/// Everything extraction needs from one parsed `.rs` file.
#[derive(Debug, Default)]
pub(super) struct FileFacts {
    pub symbols: Vec<Symbol>,
    pub mod_decls: Vec<ModDecl>,
    /// Paths of the inline `mod x { }` blocks, relative to the file's own module.
    pub inline_mods: Vec<Vec<String>>,
    pub uses: Vec<UseRef>,
    pub has_errors: bool,
}

/// Rust keeps types and modules, values, and macros in separate namespaces: one name may be
/// declared once in each.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Namespace {
    Type,
    Value,
    Macro,
}

impl Namespace {
    fn of(kind: SymbolKind) -> Self {
        match kind {
            SymbolKind::Function | SymbolKind::Method | SymbolKind::Const | SymbolKind::Static => Namespace::Value,
            SymbolKind::Macro => Namespace::Macro,
            _ => Namespace::Type,
        }
    }
}

/// An identifier without the `r#` of a raw identifier (`r#type` is the name `type`).
fn plain(ident: &str) -> String {
    ident.strip_prefix("r#").unwrap_or(ident).to_string()
}

pub(super) fn parse_file(parser: &mut Parser, path: &str, text: &str) -> Result<FileFacts, Error> {
    let tree = parser.parse(text, None).ok_or_else(|| Error::ParseAborted { path: path.to_string() })?;
    let root = tree.root_node();
    let mut walker = Walker {
        src: text.as_bytes(),
        module: path,
        facts: FileFacts::default(),
        found: Vec::new(),
        seen: BTreeSet::new(),
    };
    walker.items(root, &[], true);
    let mut facts = walker.facts;
    let type_names: BTreeSet<String> =
        walker.found.iter().filter(|(ns, _)| *ns == Namespace::Type).map(|(_, s)| s.name.clone()).collect();
    for (ns, mut symbol) in walker.found {
        if ns == Namespace::Value && type_names.contains(&symbol.name) {
            symbol.local_name = Some(symbol.name.clone());
            symbol.name.push_str(VALUE_CLASH_SUFFIX);
        }
        facts.symbols.push(symbol);
    }
    facts.has_errors = root.has_error();
    Ok(facts)
}

struct Walker<'a> {
    src: &'a [u8],
    module: &'a str,
    facts: FileFacts,
    found: Vec<(Namespace, Symbol)>,
    /// Names already taken per namespace: `#[cfg]` alternatives declare one name twice, and the
    /// first wins.
    seen: BTreeSet<(Namespace, String)>,
}

impl Walker<'_> {
    fn text(&self, node: Node) -> String {
        node.utf8_text(self.src).unwrap_or_default().to_string()
    }

    fn field_text(&self, node: Node, field: &str) -> Option<String> {
        node.child_by_field_name(field).map(|n| plain(&self.text(n)))
    }

    fn is_pub(&self, node: Node) -> bool {
        let mut cursor = node.walk();
        node.children(&mut cursor).any(|c| c.kind() == "visibility_modifier" && self.text(c) == "pub")
    }

    /// The text between `#[` and `]` of each attribute in `attrs`.
    fn attr_bodies(&self, attrs: &[Node]) -> Vec<String> {
        attrs
            .iter()
            .filter_map(|a| {
                let text = self.text(*a);
                Some(text.trim().strip_prefix("#[")?.strip_suffix(']')?.trim().to_string())
            })
            .collect()
    }

    fn items(&mut self, container: Node, inline: &[String], exported: bool) {
        let mut attrs: Vec<Node> = Vec::new();
        let mut cursor = container.walk();
        for child in container.named_children(&mut cursor) {
            match child.kind() {
                "attribute_item" => attrs.push(child),
                "line_comment" | "block_comment" => {}
                _ => {
                    self.item(child, &attrs, inline, exported);
                    attrs.clear();
                }
            }
        }
    }

    fn item(&mut self, node: Node, attrs: &[Node], inline: &[String], exported: bool) {
        let kind = match node.kind() {
            "function_item" | "function_signature_item" => Some(SymbolKind::Function),
            "struct_item" | "union_item" => Some(SymbolKind::Struct),
            "enum_item" => Some(SymbolKind::Enum),
            "trait_item" => Some(SymbolKind::Trait),
            "type_item" => Some(SymbolKind::TypeAlias),
            "const_item" => Some(SymbolKind::Const),
            "static_item" => Some(SymbolKind::Static),
            _ => None,
        };
        if let Some(kind) = kind {
            if let Some(name) = self.field_text(node, "name") {
                self.symbol(node, kind, inline, &[], &name, exported && self.is_pub(node));
            }
            return;
        }
        match node.kind() {
            "mod_item" => self.module_item(node, attrs, inline, exported),
            "impl_item" => self.impl_item(node, inline, exported),
            "foreign_mod_item" => {
                if let Some(body) = node.child_by_field_name("body") {
                    self.items(body, inline, exported);
                }
            }
            "macro_definition" => {
                let macro_export = self
                    .attr_bodies(attrs)
                    .iter()
                    .any(|body| body == "macro_export" || body.starts_with("macro_export("));
                if let Some(name) = self.field_text(node, "name") {
                    self.symbol(node, SymbolKind::Macro, &[], &[], &name, macro_export);
                }
            }
            "use_declaration" => {
                if let Some(argument) = node.child_by_field_name("argument") {
                    let mut paths = Vec::new();
                    self.flatten_use(argument, &[], &mut paths);
                    for (segments, glob, alias) in paths {
                        let bound = if glob { None } else { alias.or_else(|| segments.last().cloned()) };
                        let bound = bound.filter(|name| name != "_");
                        self.facts.uses.push(UseRef { inline: inline.to_vec(), segments, glob, bound });
                    }
                }
            }
            "extern_crate_declaration" => {
                if let Some(name) = self.field_text(node, "name") {
                    let bound = self.field_text(node, "alias").or_else(|| Some(name.clone()));
                    self.facts.uses.push(UseRef { inline: inline.to_vec(), segments: vec![name], glob: false, bound });
                }
            }
            _ => {}
        }
    }

    fn module_item(&mut self, node: Node, attrs: &[Node], inline: &[String], exported: bool) {
        let Some(name) = self.field_text(node, "name") else {
            return;
        };
        let Some(body) = node.child_by_field_name("body") else {
            let path_attr = self.attr_bodies(attrs).iter().find_map(|body| path_attribute(body));
            self.facts.mod_decls.push(ModDecl { inline: inline.to_vec(), name, path_attr });
            return;
        };
        let public = exported && self.is_pub(node);
        self.symbol(node, SymbolKind::Module, inline, &[], &name, public);
        let mut nested = inline.to_vec();
        nested.push(name);
        self.facts.inline_mods.push(nested.clone());
        self.items(body, &nested, public);
    }

    /// Inherent impls only: `pub` functions, consts and types become `Type::name`.
    fn impl_item(&mut self, node: Node, inline: &[String], exported: bool) {
        if node.child_by_field_name("trait").is_some() {
            return;
        }
        let (Some(type_node), Some(body)) = (node.child_by_field_name("type"), node.child_by_field_name("body")) else {
            return;
        };
        let type_name = self.type_name(type_node);
        let mut cursor = body.walk();
        for member in body.named_children(&mut cursor) {
            let kind = match member.kind() {
                "function_item" => SymbolKind::Method,
                "const_item" => SymbolKind::Const,
                "type_item" => SymbolKind::TypeAlias,
                _ => continue,
            };
            if let Some(name) = self.field_text(member, "name") {
                let public = exported && self.is_pub(member);
                self.symbol(member, kind, inline, std::slice::from_ref(&type_name), &name, public);
            }
        }
    }

    /// The type an inherent `impl` is for, without generic arguments, a leading path or `dyn`.
    fn type_name(&self, node: Node) -> String {
        let inner = match node.kind() {
            "generic_type" => node.child_by_field_name("type"),
            "scoped_type_identifier" => node.child_by_field_name("name"),
            "dynamic_type" => node.child_by_field_name("trait"),
            "bounded_type" => node.named_child(0),
            _ => None,
        };
        inner.map_or_else(|| plain(&self.text(node)), |n| self.type_name(n))
    }

    /// Records an exported symbol named `inline::owner::name`. `name` masks the hash, so a rename
    /// keeps it.
    fn symbol(&mut self, node: Node, kind: SymbolKind, inline: &[String], owner: &[String], name: &str, public: bool) {
        if !public {
            return;
        }
        let namespace = Namespace::of(kind);
        let suffix = if kind == SymbolKind::Macro { MACRO_SUFFIX } else { "" };
        let plain_name = inline.iter().chain(owner).map(String::as_str).chain([name]).collect::<Vec<_>>().join("::");
        let full = plain_name.clone() + suffix;
        if !self.seen.insert((namespace, full.clone())) {
            return;
        }
        self.found.push((
            namespace,
            Symbol {
                module: self.module.to_string(),
                name: full,
                kind,
                file: None,
                body_hash: body_hash(&self.text(node), name),
                local_name: (!suffix.is_empty()).then_some(plain_name),
                lines: Some(lines_of(node)),
            },
        ));
    }

    fn path_segments(&self, node: Node) -> Vec<String> {
        self.text(node)
            .split("::")
            .map(|s| plain(&s.split_whitespace().collect::<String>()))
            .filter(|s| !s.is_empty())
            .collect()
    }

    fn flatten_use(&self, node: Node, prefix: &[String], out: &mut Vec<(Vec<String>, bool, Option<String>)>) {
        let with_prefix = |tail: Vec<String>| prefix.iter().cloned().chain(tail).collect::<Vec<_>>();
        match node.kind() {
            "use_list" => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor).filter(|c| !c.kind().ends_with("comment")) {
                    self.flatten_use(child, prefix, out);
                }
            }
            "scoped_use_list" => {
                let head = node.child_by_field_name("path").map(|p| self.path_segments(p)).unwrap_or_default();
                if let Some(list) = node.child_by_field_name("list") {
                    self.flatten_use(list, &with_prefix(head), out);
                }
            }
            "use_as_clause" => {
                if let Some(path) = node.child_by_field_name("path") {
                    let start = out.len();
                    self.flatten_use(path, prefix, out);
                    let alias = self.field_text(node, "alias");
                    for entry in &mut out[start..] {
                        entry.2.clone_from(&alias);
                    }
                }
            }
            "use_wildcard" => {
                let head = node.named_child(0).map(|p| self.path_segments(p)).unwrap_or_default();
                out.push((with_prefix(head), true, None));
            }
            "self" if !prefix.is_empty() => out.push((prefix.to_vec(), false, None)),
            _ => out.push((with_prefix(self.path_segments(node)), false, None)),
        }
    }
}

/// The file named by a `path = "..."` attribute body.
fn path_attribute(body: &str) -> Option<String> {
    let rest = body.strip_prefix("path")?.trim_start().strip_prefix('=')?.trim();
    Some(rest.strip_prefix('"')?.strip_suffix('"')?.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> FileFacts {
        let mut parser = Parser::new();
        parser.set_language(&tree_sitter_rust::LANGUAGE.into()).unwrap();
        parse_file(&mut parser, "m.rs", text).unwrap()
    }

    fn symbols(text: &str) -> Vec<(String, SymbolKind)> {
        parse(text).symbols.into_iter().map(|s| (s.name, s.kind)).collect()
    }

    #[test]
    fn test_symbols_visibility_table() {
        let cases = [
            ("pub fn f() {}", vec![("f", SymbolKind::Function)]),
            ("fn f() {}", vec![]),
            ("pub(crate) fn f() {}", vec![]),
            ("pub(super) fn f() {}", vec![]),
            ("pub(in crate::a) fn f() {}", vec![]),
            ("pub(self) fn f() {}", vec![]),
        ];
        for (text, want) in cases {
            let want: Vec<(String, SymbolKind)> = want.into_iter().map(|(n, k)| (n.to_string(), k)).collect();
            assert_eq!(symbols(text), want, "{text}");
        }
    }

    #[test]
    fn test_symbols_item_kind_table() {
        let cases = [
            ("pub struct S;", "S", SymbolKind::Struct),
            ("pub struct S { a: u8 }", "S", SymbolKind::Struct),
            ("pub union U { a: u8 }", "U", SymbolKind::Struct),
            ("pub enum E { A }", "E", SymbolKind::Enum),
            ("pub trait T {}", "T", SymbolKind::Trait),
            ("pub type A = u8;", "A", SymbolKind::TypeAlias),
            ("pub const C: u8 = 1;", "C", SymbolKind::Const),
            ("pub static S: u8 = 1;", "S", SymbolKind::Static),
            ("pub async fn f() {}", "f", SymbolKind::Function),
            ("pub mod m {}", "m", SymbolKind::Module),
            ("#[macro_export]\nmacro_rules! mac { () => {} }", "mac!", SymbolKind::Macro),
            ("#[macro_export(local_inner_macros)]\nmacro_rules! mac { () => {} }", "mac!", SymbolKind::Macro),
        ];
        for (text, name, kind) in cases {
            assert_eq!(symbols(text), [(name.to_string(), kind)], "{text}");
        }
        assert!(symbols("macro_rules! mac { () => {} }").is_empty());
        assert!(symbols("#[derive(Debug)]\nstruct S;").is_empty());
    }

    #[test]
    fn test_symbols_inherent_methods_table() {
        let cases = [
            ("impl S { pub fn m() {} fn p() {} }", vec!["S::m"]),
            ("impl<T: Clone> S<T> { pub fn m(&self) {} }", vec!["S::m"]),
            ("impl a::S { pub fn m() {} }", vec!["S::m"]),
            ("impl Tr for S { fn m() {} }", vec![]),
            ("impl<T> Tr<T> for S<T> { pub fn m() {} }", vec![]),
            ("impl S { pub(crate) fn m() {} pub fn n() {} }", vec!["S::n"]),
            ("impl dyn Tr { pub fn m() {} }", vec!["Tr::m"]),
            ("impl dyn Tr + Send { pub fn m() {} }", vec!["Tr::m"]),
            ("impl<T> dyn Tr<T> { pub fn m() {} }", vec!["Tr::m"]),
            ("impl r#type { pub fn r#fn() {} }", vec!["type::fn"]),
        ];
        for (text, want) in cases {
            let got: Vec<String> = symbols(text).into_iter().map(|(n, _)| n).collect();
            assert_eq!(got, want, "{text}");
            assert!(symbols(text).iter().all(|(_, k)| *k == SymbolKind::Method), "{text}");
        }
    }

    #[test]
    fn test_symbols_associated_items_and_foreign_items() {
        let cases = [
            (
                "impl S { pub const X: u8 = 1; pub type A = u8; const P: u8 = 2; }",
                vec![("S::A", SymbolKind::TypeAlias), ("S::X", SymbolKind::Const)],
            ),
            (
                "extern \"C\" { pub fn x(); fn hidden(); pub static Y: u8; }",
                vec![("x", SymbolKind::Function), ("Y", SymbolKind::Static)],
            ),
            ("impl Tr for S { const X: u8 = 1; }", vec![]),
        ];
        for (text, mut want) in cases {
            let mut got: Vec<(String, SymbolKind)> = symbols(text);
            got.sort();
            want.sort_by(|a, b| a.0.cmp(b.0));
            let got: Vec<(&str, SymbolKind)> = got.iter().map(|(n, k)| (n.as_str(), *k)).collect();
            assert_eq!(got, want, "{text}");
        }
    }

    #[test]
    fn test_symbols_raw_identifiers_lose_their_prefix() {
        for (text, want) in
            [("pub fn r#type() {}", "type"), ("pub struct r#async;", "async"), ("pub mod r#match {}", "match")]
        {
            assert_eq!(symbols(text)[0].0, want, "{text}");
        }
        let facts = parse("mod r#async;\nuse crate::r#type::{r#fn as r#as, Y};");
        assert_eq!(facts.mod_decls[0].name, "async");
        assert_eq!(facts.uses[0].specifier(), "crate::type::fn");
        assert_eq!(facts.uses[0].bound.as_deref(), Some("as"));
        assert_eq!(facts.uses[1].bound.as_deref(), Some("Y"));
    }

    #[test]
    fn test_suffixed_symbols_answer_to_their_plain_name() {
        let facts = parse(
            "pub mod json {}\npub fn json() {}\n#[macro_export]\nmacro_rules! mac { () => {} }\npub fn plain() {}",
        );
        let answers = |name: &str| -> Vec<String> {
            facts.symbols.iter().filter(|s| s.answers_to(name)).map(|s| s.name.clone()).collect()
        };
        assert_eq!(answers("mac"), ["mac!"]);
        assert_eq!(answers("json"), ["json", "json()"]);
        assert_eq!(answers("plain"), ["plain"]);
        assert_eq!(facts.symbols.iter().find(|s| s.name == "plain").unwrap().local_name, None);
    }

    #[test]
    fn test_symbols_namespaces_do_not_drop_each_other() {
        let cases = [
            ("pub mod json {}\npub fn json() {}", vec!["json", "json()"]),
            ("pub fn json() {}\npub mod json {}", vec!["json", "json()"]),
            ("#[macro_export]\nmacro_rules! vec2 { () => {} }\npub fn vec2() {}", vec!["vec2", "vec2!"]),
            ("pub struct S;\npub const S: u8 = 1;", vec!["S", "S()"]),
            ("pub fn f() {}\npub fn f() {}", vec!["f"]),
            ("pub mod m {}\npub struct m;", vec!["m"]),
        ];
        for (text, want) in cases {
            let mut got: Vec<String> = symbols(text).into_iter().map(|(n, _)| n).collect();
            got.sort();
            assert_eq!(got, want, "{text}");
        }
    }

    #[test]
    fn test_symbols_inline_modules_table() {
        let cases = [
            ("pub mod m { pub fn f() {} fn g() {} }", vec!["m", "m::f"]),
            ("mod m { pub fn f() {} }", vec![]),
            ("pub(crate) mod m { pub fn f() {} }", vec![]),
            ("pub mod a { pub mod b { pub struct S; } }", vec!["a", "a::b", "a::b::S"]),
            ("pub mod a { mod b { pub struct S; } }", vec!["a"]),
            ("pub mod m { impl S { pub fn x() {} } }", vec!["m", "m::S::x"]),
            ("mod m { #[macro_export] macro_rules! mac { () => {} } }", vec!["mac!"]),
        ];
        for (text, want) in cases {
            let got: Vec<String> = symbols(text).into_iter().map(|(n, _)| n).collect();
            assert_eq!(got, want, "{text}");
        }
    }

    #[test]
    fn test_symbols_cfg_alternatives_keep_the_first() {
        let got = symbols("#[cfg(unix)]\npub fn f() {}\n#[cfg(not(unix))]\npub fn f() {}");
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn test_mod_decls_table() {
        let facts = parse("mod a;\n#[path = \"x/y.rs\"]\nmod b;\nmod c { mod d; }\nmod e { }");
        let got: Vec<(Vec<&str>, &str, Option<&str>)> = facts
            .mod_decls
            .iter()
            .map(|d| (d.inline.iter().map(String::as_str).collect(), d.name.as_str(), d.path_attr.as_deref()))
            .collect();
        assert_eq!(got, [(vec![], "a", None), (vec![], "b", Some("x/y.rs")), (vec!["c"], "d", None)]);
        assert_eq!(facts.inline_mods, [vec!["c".to_string()], vec!["e".to_string()]]);
        assert_eq!(facts.mod_decls[2].specifier(), "c::d");
    }

    #[test]
    fn test_uses_flatten_table() {
        let cases = [
            ("use a::b;", vec!["a::b"]),
            ("use a::{b, c::d};", vec!["a::b", "a::c::d"]),
            ("use a::{self, b as c};", vec!["a", "a::b"]),
            ("use r#a::r#b;", vec!["a::b"]),
            ("use a::*;", vec!["a::*"]),
            ("use a::{b::*, c};", vec!["a::b::*", "a::c"]),
            ("use {a, b::c};", vec!["a", "b::c"]),
            ("use a as b;", vec!["a"]),
            ("pub use crate::x::Y;", vec!["crate::x::Y"]),
            ("use super::super::z;", vec!["super::super::z"]),
            ("use self::q::{r, s};", vec!["self::q::r", "self::q::s"]),
            ("use ::std::fmt;", vec!["std::fmt"]),
            ("extern crate serde;", vec!["serde"]),
            ("extern crate serde as s;", vec!["serde"]),
            ("use a::{b::{c, d}, e};", vec!["a::b::c", "a::b::d", "a::e"]),
        ];
        for (text, want) in cases {
            let got: Vec<String> = parse(text).uses.iter().map(UseRef::specifier).collect();
            assert_eq!(got, want, "{text}");
        }
    }

    #[test]
    fn test_uses_bound_names_table() {
        let cases = [
            ("use a::b;", vec![Some("b")]),
            ("use a::b as c;", vec![Some("c")]),
            ("use a::*;", vec![None]),
            ("use a as _;", vec![None]),
            ("use a::{self, b};", vec![Some("a"), Some("b")]),
            ("extern crate b as bee;", vec![Some("bee")]),
            ("extern crate b;", vec![Some("b")]),
        ];
        for (text, want) in cases {
            let got: Vec<Option<String>> = parse(text).uses.iter().map(|u| u.bound.clone()).collect();
            let want: Vec<Option<String>> = want.into_iter().map(|w| w.map(str::to_string)).collect();
            assert_eq!(got, want, "{text}");
        }
    }

    #[test]
    fn test_uses_inside_inline_modules_record_their_scope() {
        let facts = parse("mod t { use super::*; }");
        assert_eq!(facts.uses[0].inline, ["t"]);
    }

    #[test]
    fn test_parse_flags_syntax_errors() {
        assert!(parse("pub fn f( {").has_errors);
        assert!(!parse("pub fn f() {}").has_errors);
    }

    #[test]
    fn test_body_hash_ignores_attributes_docs_and_own_name() {
        let plain = symbols_with_hash("pub fn a(x: u8) -> u8 { x + 1 }");
        let renamed = symbols_with_hash("/// docs\n#[inline]\npub fn b(x: u8) -> u8 { x + 1 }");
        let edited = symbols_with_hash("pub fn a(x: u8) -> u8 { x + 2 }");
        assert_eq!(plain, renamed);
        assert_ne!(plain, edited);
    }

    fn symbols_with_hash(text: &str) -> u64 {
        parse(text).symbols[0].body_hash
    }
}
