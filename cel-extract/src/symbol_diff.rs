use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::extraction::{Extraction, Symbol, SymbolKind};
use crate::hunks::LineRange;

/// What happened to one symbol between two extractions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum SymbolChangeKind {
    Added,
    Removed,
    /// Same module and name, different declaration text.
    Changed,
    /// Same module, same declaration text under a new name.
    Renamed {
        from: String,
    },
}

/// A symbol that differs between two extractions. `module` and `file` are where the symbol lives
/// in the newer extraction, or in the older one for a removed symbol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymbolChange {
    pub module: String,
    /// The defining file when the module spans several, as on `Symbol::file`.
    pub file: Option<String>,
    pub name: String,
    pub kind: SymbolKind,
    /// Where the declaration sits: in the older file for a removed symbol, else in the newer one.
    pub lines: Option<LineRange>,
    pub change: SymbolChangeKind,
}

impl SymbolChange {
    /// Whether the symbol is defined in the source file `path`.
    pub fn is_in_file(&self, path: &str) -> bool {
        match &self.file {
            Some(file) => file == path,
            None => self.module == path,
        }
    }
}

/// Compares the symbols of two extractions, sorted by module then name. `moved_modules` maps a
/// module's old path to its new one (a git rename of a one-file module), so moving a file without
/// editing it reports nothing. A package-level module that moves is not followed: its symbols read
/// as removed from the old module and added to the new one.
pub fn diff_symbols(
    base: &Extraction,
    head: &Extraction,
    moved_modules: &BTreeMap<String, String>,
) -> Vec<SymbolChange> {
    let key = |module: &str, name: &str| (module.to_string(), name.to_string());
    let base_by_key: BTreeMap<(String, String), &Symbol> =
        base.symbols.iter().map(|s| (key(moved_modules.get(&s.module).unwrap_or(&s.module), &s.name), s)).collect();
    let head_by_key: BTreeMap<(String, String), &Symbol> =
        head.symbols.iter().map(|s| (key(&s.module, &s.name), s)).collect();

    let mut out = Vec::new();
    let mut removed: Vec<(&(String, String), &Symbol)> = Vec::new();
    for (k, base_symbol) in &base_by_key {
        match head_by_key.get(k) {
            Some(head_symbol) if head_symbol.body_hash != base_symbol.body_hash => {
                out.push(change_of(head_symbol, SymbolChangeKind::Changed));
            }
            Some(_) => {}
            None => removed.push((k, base_symbol)),
        }
    }
    let mut paired: BTreeSet<&(String, String)> = BTreeSet::new();
    for (k, head_symbol) in &head_by_key {
        if base_by_key.contains_key(k) {
            continue;
        }
        let twin = removed
            .iter()
            .find(|(rk, rs)| rk.0 == k.0 && rs.body_hash == head_symbol.body_hash && !paired.contains(rk));
        match twin {
            Some((rk, rs)) => {
                paired.insert(rk);
                out.push(change_of(head_symbol, SymbolChangeKind::Renamed { from: rs.name.clone() }));
            }
            None => out.push(change_of(head_symbol, SymbolChangeKind::Added)),
        }
    }
    for (k, base_symbol) in removed {
        if !paired.contains(k) {
            out.push(change_of(base_symbol, SymbolChangeKind::Removed));
        }
    }
    out.sort_by(|a, b| (&a.module, &a.name).cmp(&(&b.module, &b.name)));
    out
}

fn change_of(symbol: &Symbol, change: SymbolChangeKind) -> SymbolChange {
    SymbolChange {
        module: symbol.module.clone(),
        file: symbol.file.clone(),
        name: symbol.name.clone(),
        kind: symbol.kind,
        lines: symbol.lines,
        change,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sym(module: &str, name: &str, hash: u64) -> Symbol {
        Symbol {
            module: module.into(),
            name: name.into(),
            kind: SymbolKind::Function,
            file: None,
            body_hash: hash,
            lines: None,
            local_name: None,
        }
    }

    fn extraction(symbols: Vec<Symbol>) -> Extraction {
        Extraction { symbols, ..Extraction::default() }
    }

    fn moves(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(from, to)| (from.to_string(), to.to_string())).collect()
    }

    /// (module, name, change) of every difference, for compact table assertions.
    fn summary(changes: &[SymbolChange]) -> Vec<(String, String, SymbolChangeKind)> {
        changes.iter().map(|c| (c.module.clone(), c.name.clone(), c.change.clone())).collect()
    }

    #[test]
    fn test_diff_symbols_table() {
        struct Case {
            name: &'static str,
            base: Vec<Symbol>,
            head: Vec<Symbol>,
            moved: BTreeMap<String, String>,
            want: Vec<(&'static str, &'static str, SymbolChangeKind)>,
        }
        let renamed = |from: &str| SymbolChangeKind::Renamed { from: from.into() };
        let cases = [
            Case {
                name: "identical",
                base: vec![sym("a.ts", "f", 1)],
                head: vec![sym("a.ts", "f", 1)],
                moved: moves(&[]),
                want: vec![],
            },
            Case {
                name: "body edit",
                base: vec![sym("a.ts", "f", 1)],
                head: vec![sym("a.ts", "f", 2)],
                moved: moves(&[]),
                want: vec![("a.ts", "f", SymbolChangeKind::Changed)],
            },
            Case {
                name: "added and removed",
                base: vec![sym("a.ts", "old", 1)],
                head: vec![sym("a.ts", "new", 2)],
                moved: moves(&[]),
                want: vec![("a.ts", "new", SymbolChangeKind::Added), ("a.ts", "old", SymbolChangeKind::Removed)],
            },
            Case {
                name: "rename keeps the hash",
                base: vec![sym("a.ts", "old", 7)],
                head: vec![sym("a.ts", "new", 7)],
                moved: moves(&[]),
                want: vec![("a.ts", "new", renamed("old"))],
            },
            Case {
                name: "same hash in another module is not a rename",
                base: vec![sym("a.ts", "f", 7)],
                head: vec![sym("b.ts", "f", 7)],
                moved: moves(&[]),
                want: vec![("a.ts", "f", SymbolChangeKind::Removed), ("b.ts", "f", SymbolChangeKind::Added)],
            },
            Case {
                name: "file move without edits reports nothing",
                base: vec![sym("a.ts", "f", 7)],
                head: vec![sym("b.ts", "f", 7)],
                moved: moves(&[("a.ts", "b.ts")]),
                want: vec![],
            },
            Case {
                name: "file move with an edit reports the edit in the new module",
                base: vec![sym("a.ts", "f", 7)],
                head: vec![sym("b.ts", "f", 8)],
                moved: moves(&[("a.ts", "b.ts")]),
                want: vec![("b.ts", "f", SymbolChangeKind::Changed)],
            },
            Case {
                name: "two renames with the same hash pair up once each",
                base: vec![sym("a.ts", "x", 7), sym("a.ts", "y", 7)],
                head: vec![sym("a.ts", "p", 7), sym("a.ts", "q", 7)],
                moved: moves(&[]),
                want: vec![("a.ts", "p", renamed("x")), ("a.ts", "q", renamed("y"))],
            },
        ];
        for case in cases {
            let got = diff_symbols(&extraction(case.base), &extraction(case.head), &case.moved);
            let want: Vec<_> = case.want.into_iter().map(|(m, n, c)| (m.to_string(), n.to_string(), c)).collect();
            assert_eq!(summary(&got), want, "{}", case.name);
        }
    }

    #[test]
    fn test_symbol_change_is_in_file_uses_the_defining_file_of_package_modules() {
        let single = SymbolChange {
            module: "a.ts".into(),
            file: None,
            name: "f".into(),
            kind: SymbolKind::Function,
            lines: None,
            change: SymbolChangeKind::Added,
        };
        let packaged = SymbolChange { module: "pkg".into(), file: Some("pkg/x.go".into()), ..single.clone() };
        assert!(single.is_in_file("a.ts") && !single.is_in_file("b.ts"));
        assert!(packaged.is_in_file("pkg/x.go") && !packaged.is_in_file("pkg"));
    }
}
