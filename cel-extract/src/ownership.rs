use std::collections::{BTreeMap, BTreeSet};

use cel_core::{CodeRef, Id};
use globset::GlobBuilder;

use crate::extraction::Extraction;

/// Which nodes own which extracted modules: the reverse of the node-to-code direction that drift
/// checks. Ownership is per module, never per symbol, so a node that points at one function still
/// owns the file around it and nobody has to enumerate every symbol to be covered.
///
/// A ref owns a module when its path is the module, a source file of a package-level module, a
/// directory the module sits under, or a glob the module matches (`*` stays inside one directory).
/// A ref whose glob does not compile owns nothing; the code-ref check already reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ownership {
    /// Every module of the extraction, with the nodes that own it; empty when unowned.
    owners: BTreeMap<String, BTreeSet<Id>>,
    /// Source file to owning module, for the files of package-level modules.
    sources: BTreeMap<String, String>,
}

const GLOB_CHARS: [char; 4] = ['*', '?', '[', '{'];

impl Ownership {
    /// Resolves every `(node, ref)` pair against the extraction's modules.
    pub fn build<'a>(extraction: &Extraction, refs: impl IntoIterator<Item = (&'a Id, &'a CodeRef)>) -> Self {
        Self::build_covering(extraction, std::iter::empty::<String>(), refs)
    }

    /// Like [`Ownership::build`], and also resolves `extra_paths`: files the extractor does not
    /// turn into modules (markdown a node describes, configuration) whose owners a caller still
    /// wants. They are matched like modules and show up in [`Ownership::unowned`] when no ref
    /// reaches them.
    pub fn build_covering<'a>(
        extraction: &Extraction,
        extra_paths: impl IntoIterator<Item = String>,
        refs: impl IntoIterator<Item = (&'a Id, &'a CodeRef)>,
    ) -> Self {
        let universe: BTreeSet<String> = extraction.modules.iter().cloned().chain(extra_paths).collect();
        let mut owners: BTreeMap<String, BTreeSet<Id>> =
            universe.iter().map(|p| (p.clone(), BTreeSet::new())).collect();
        for (node, code_ref) in refs {
            for path in paths_named(&universe, &extraction.sources, &code_ref.path) {
                if let Some(set) = owners.get_mut(&path) {
                    set.insert(node.clone());
                }
            }
        }
        Self { owners, sources: extraction.sources.clone() }
    }

    /// The nodes owning `path`, a module or a source file of one; empty when unowned or unknown.
    pub fn owners_of(&self, path: &str) -> impl Iterator<Item = &Id> {
        let module = self.sources.get(path).map_or(path, String::as_str);
        self.owners.get(module).into_iter().flatten()
    }

    /// Modules no node owns, sorted.
    pub fn unowned(&self) -> impl Iterator<Item = &str> {
        self.owners.iter().filter(|(_, nodes)| nodes.is_empty()).map(|(module, _)| module.as_str())
    }
}

/// The members of `universe` a ref path names: the path itself, the module owning that source
/// file, the members under that directory, or the members a glob matches.
fn paths_named(universe: &BTreeSet<String>, sources: &BTreeMap<String, String>, path: &str) -> Vec<String> {
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        return Vec::new();
    }
    if universe.contains(path) {
        return vec![path.to_string()];
    }
    if let Some(owner) = sources.get(path) {
        return vec![owner.clone()];
    }
    if path.contains(GLOB_CHARS) {
        let Ok(glob) = GlobBuilder::new(path).literal_separator(true).build() else {
            return Vec::new();
        };
        let matcher = glob.compile_matcher();
        return universe.iter().filter(|m| matcher.is_match(m.as_str())).cloned().collect();
    }
    let prefix = format!("{path}/");
    universe.iter().filter(|m| m.starts_with(&prefix)).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(s: &str) -> Id {
        Id::new(s).unwrap()
    }

    fn code_ref(path: &str, symbol: &str) -> CodeRef {
        CodeRef { path: path.into(), symbol: symbol.into() }
    }

    fn extraction(modules: &[&str], sources: &[(&str, &str)]) -> Extraction {
        Extraction {
            modules: modules.iter().map(|m| m.to_string()).collect(),
            sources: sources.iter().map(|(f, m)| (f.to_string(), m.to_string())).collect(),
            ..Extraction::default()
        }
    }

    fn unowned(ownership: &Ownership) -> Vec<&str> {
        ownership.unowned().collect()
    }

    #[test]
    fn test_ownership_ref_forms() {
        let ex = extraction(
            &["src/a.ts", "src/b.ts", "src/deep/c.ts", "pkg/net"],
            &[("pkg/net/conn.go", "pkg/net"), ("pkg/net/dial.go", "pkg/net")],
        );
        // (ref path, symbol, modules it must own)
        let cases: [(&str, &str, &[&str]); 7] = [
            ("src/a.ts", "", &["src/a.ts"]),
            ("src/a.ts", "run", &["src/a.ts"]),
            ("src", "", &["src/a.ts", "src/b.ts", "src/deep/c.ts"]),
            ("src/", "", &["src/a.ts", "src/b.ts", "src/deep/c.ts"]),
            ("src/*.ts", "", &["src/a.ts", "src/b.ts"]),
            ("src/**/*.ts", "", &["src/a.ts", "src/b.ts", "src/deep/c.ts"]),
            ("pkg/net/dial.go", "", &["pkg/net"]),
        ];
        for (path, symbol, want) in cases {
            let node = id("n");
            let ref_ = code_ref(path, symbol);
            let ownership = Ownership::build(&ex, [(&node, &ref_)]);
            let got: Vec<&str> =
                ex.modules.iter().map(String::as_str).filter(|m| ownership.owners_of(m).next().is_some()).collect();
            let mut want = want.to_vec();
            want.sort();
            assert_eq!(got, want, "{path}#{symbol}");
        }
    }

    #[test]
    fn test_ownership_unowned_lists_what_no_ref_reaches() {
        let ex = extraction(&["a.ts", "b.ts", "c.ts"], &[]);
        let node = id("n");
        let ref_ = code_ref("b.ts", "");
        let ownership = Ownership::build(&ex, [(&node, &ref_)]);
        assert_eq!(unowned(&ownership), ["a.ts", "c.ts"]);
    }

    #[test]
    fn test_ownership_two_nodes_share_a_module() {
        let ex = extraction(&["a.ts"], &[]);
        let (n1, n2) = (id("n1"), id("n2"));
        let r = code_ref("a.ts", "");
        let ownership = Ownership::build(&ex, [(&n1, &r), (&n2, &r)]);
        assert_eq!(ownership.owners_of("a.ts").collect::<Vec<_>>(), [&n1, &n2]);
    }

    #[test]
    fn test_ownership_source_file_resolves_to_its_module_owners() {
        let ex = extraction(&["pkg/net"], &[("pkg/net/conn.go", "pkg/net")]);
        let node = id("n");
        let r = code_ref("pkg/net", "");
        let ownership = Ownership::build(&ex, [(&node, &r)]);
        assert_eq!(ownership.owners_of("pkg/net/conn.go").collect::<Vec<_>>(), [&node]);
    }

    #[test]
    fn test_ownership_refs_that_match_nothing_own_nothing() {
        let ex = extraction(&["a.ts"], &[]);
        let node = id("n");
        for path in ["", "missing.ts", "src/[", "ab"] {
            let r = code_ref(path, "");
            let ownership = Ownership::build(&ex, [(&node, &r)]);
            assert_eq!(unowned(&ownership), ["a.ts"], "{path:?}");
        }
    }

    #[test]
    fn test_ownership_directory_prefix_needs_a_separator() {
        let ex = extraction(&["src/a.ts", "srcx/b.ts"], &[]);
        let node = id("n");
        let r = code_ref("src", "");
        let ownership = Ownership::build(&ex, [(&node, &r)]);
        assert_eq!(unowned(&ownership), ["srcx/b.ts"]);
    }

    #[test]
    fn test_ownership_covering_resolves_files_that_are_not_modules() {
        let ex = extraction(&["src/a.ts"], &[]);
        let node = id("n");
        let doc = code_ref("docs", "");
        let extra = ["docs/guide.md".to_string(), "Cargo.lock".to_string()];
        let ownership = Ownership::build_covering(&ex, extra, [(&node, &doc)]);
        assert_eq!(ownership.owners_of("docs/guide.md").collect::<Vec<_>>(), [&node]);
        assert_eq!(unowned(&ownership), ["Cargo.lock", "src/a.ts"]);
    }

    #[test]
    fn test_ownership_unknown_path_has_no_owners() {
        assert_eq!(Ownership::default().owners_of("nope.ts").count(), 0);
    }
}
