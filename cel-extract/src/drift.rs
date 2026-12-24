use std::collections::HashMap;

use cel_core::{CodeRef, Id};
use globset::GlobBuilder;
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::extraction::Extraction;
use crate::idmap::{ElementKey, IdMap};
use crate::reconcile::{EventKind, ReconcileEvent};

/// A model code ref plus the elements it pointed at when a human last confirmed it. Drift is
/// judged against those ids, so renames that keep an id read as `Moved`, not lost.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnchoredRef {
    pub code_ref: CodeRef,
    /// Sorted by id.
    pub anchors: Vec<Anchor>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    pub id: Id,
    /// Body hash when the anchor is a symbol; modules have none.
    pub body_hash: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriftStatus {
    Ok,
    /// Still anchored where it was, but the symbol's body hash changed.
    Drifted,
    /// The anchored elements live elsewhere now. Re-anchoring means calling [`anchor`] on a
    /// target.
    Moved {
        targets: Vec<CodeRef>,
        probable: bool,
    },
    /// The ref resolves to a different set of elements than it is anchored to.
    Ambiguous {
        found: usize,
        anchored: usize,
    },
    /// The ref cannot be evaluated, for example because its glob does not compile.
    Invalid {
        reason: String,
    },
    /// Every anchored element is gone; `merged_into` names the module that absorbed it, if any.
    Missing {
        merged_into: Option<ElementKey>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefDrift {
    pub status: DriftStatus,
    /// The ref matched modules by pattern. Those change whenever a matching file appears or goes,
    /// so they are flagged and left out of [`actionable`].
    pub glob: bool,
}

const GLOB_CHARS: [char; 4] = ['*', '?', '[', '{'];

struct Resolved {
    ids: Vec<Id>,
    glob: bool,
}

/// Resolves a ref to the ids it names in the current model, sorted. A path that names a module
/// exactly is never a glob, so `src/pages/[id].ts` works; only a path that matches no module and
/// holds glob characters is compiled as a pattern, where `*` stays inside one directory.
fn resolve(ids: &IdMap, extraction: &Extraction, code_ref: &CodeRef) -> Result<Resolved, Error> {
    // A source file of a package-level module resolves as the module that owns it.
    let owner = extraction.sources.get(&code_ref.path).filter(|_| !extraction.modules.contains(&code_ref.path));
    let code_path = owner.unwrap_or(&code_ref.path);
    let element = |path: &str| {
        let key = if code_ref.symbol.is_empty() {
            ElementKey::module(path)
        } else {
            ElementKey::symbol(path, &code_ref.symbol)
        };
        ids.get(&key).cloned()
    };
    let exact = extraction.modules.contains(code_path);
    if exact || !code_path.contains(GLOB_CHARS) {
        return Ok(Resolved { ids: element(code_path).into_iter().collect(), glob: false });
    }
    let matcher = GlobBuilder::new(&code_ref.path)
        .literal_separator(true)
        .build()
        .map_err(|e| Error::BadGlob { pattern: code_ref.path.clone(), reason: e.kind().to_string() })?
        .compile_matcher();
    let mut found: Vec<Id> =
        extraction.modules.iter().filter(|m| matcher.is_match(m.as_str())).filter_map(|m| element(m)).collect();
    found.sort();
    Ok(Resolved { ids: found, glob: true })
}

fn body_hashes(extraction: &Extraction) -> HashMap<(&str, &str), u64> {
    extraction.symbols.iter().map(|s| ((s.module.as_str(), s.name.as_str()), s.body_hash)).collect()
}

/// Records what `code_ref` resolves to right now. An empty symbol means the module itself.
pub fn anchor(ids: &IdMap, extraction: &Extraction, code_ref: CodeRef) -> Result<AnchoredRef, Error> {
    let hashes = body_hashes(extraction);
    let anchors = resolve(ids, extraction, &code_ref)?
        .ids
        .into_iter()
        .map(|id| {
            let body_hash = match ids.key_of(&id) {
                Some(ElementKey::Symbol { module, name }) => hashes.get(&(module.as_str(), name.as_str())).copied(),
                _ => None,
            };
            Anchor { id, body_hash }
        })
        .collect();
    Ok(AnchoredRef { code_ref, anchors })
}

/// Defining file of every symbol whose module spans several files (Go packages).
fn symbol_files(extraction: &Extraction) -> HashMap<(&str, &str), &str> {
    extraction.symbols.iter().filter_map(|s| Some(((s.module.as_str(), s.name.as_str()), s.file.as_deref()?))).collect()
}

/// The ref that names `key`. A symbol in a multi-file module is named by its defining file, so a
/// rewrite keeps a file ref a file ref. A module has no single file, so it stays the module path:
/// a Go file ref without a symbol that moves is retargeted to its package directory.
fn code_ref_of(key: &ElementKey, files: &HashMap<(&str, &str), &str>) -> CodeRef {
    match key {
        ElementKey::Module(path) => CodeRef { codebase: None, path: path.clone(), symbol: String::new() },
        ElementKey::Symbol { module, name } => {
            let path = files.get(&(module.as_str(), name.as_str())).map_or(module.as_str(), |f| *f);
            CodeRef { codebase: None, path: path.to_string(), symbol: name.clone() }
        }
    }
}

/// Judges every ref against the new extraction and id map, in input order. A ref that cannot be
/// evaluated gets `Invalid`; it never stops the others.
pub fn check_drift(
    ids: &IdMap,
    extraction: &Extraction,
    refs: &[AnchoredRef],
    events: &[ReconcileEvent],
) -> Vec<RefDrift> {
    let hashes = body_hashes(extraction);
    let files = symbol_files(extraction);
    refs.iter()
        .map(|r| match resolve(ids, extraction, &r.code_ref) {
            Ok(now) => RefDrift { status: drift_of(ids, &hashes, &files, r, &now.ids, events), glob: now.glob },
            Err(e) => RefDrift { status: DriftStatus::Invalid { reason: e.to_string() }, glob: false },
        })
        .collect()
}

fn drift_of(
    ids: &IdMap,
    hashes: &HashMap<(&str, &str), u64>,
    files: &HashMap<(&str, &str), &str>,
    r: &AnchoredRef,
    now: &[Id],
    events: &[ReconcileEvent],
) -> DriftStatus {
    let anchored: Vec<&Id> = r.anchors.iter().map(|a| &a.id).collect();
    if !now.is_empty() && now.iter().eq(anchored.iter().copied()) {
        let changed = r.anchors.iter().any(|a| {
            let current = match ids.key_of(&a.id) {
                Some(ElementKey::Symbol { module, name }) => hashes.get(&(module.as_str(), name.as_str())).copied(),
                _ => None,
            };
            a.body_hash.is_some() && current != a.body_hash
        });
        return if changed { DriftStatus::Drifted } else { DriftStatus::Ok };
    }
    let alive: Vec<&Id> = anchored.iter().copied().filter(|id| ids.key_of(id).is_some()).collect();
    if now.is_empty() {
        if alive.is_empty() {
            let merged_into = events
                .iter()
                .find(|e| e.kind == EventKind::ModuleMerged && e.id.as_ref().is_some_and(|id| anchored.contains(&id)))
                .and_then(|e| e.to.clone());
            return DriftStatus::Missing { merged_into };
        }
        let targets = alive.iter().filter_map(|id| ids.key_of(id)).map(|k| code_ref_of(k, files)).collect();
        let probable = events.iter().any(|e| e.probable && e.id.as_ref().is_some_and(|id| alive.contains(&id)));
        return DriftStatus::Moved { targets, probable };
    }
    DriftStatus::Ambiguous { found: now.len(), anchored: anchored.len() }
}

/// Drift worth a human's attention now: everything except glob refs.
pub fn actionable(drift: &[RefDrift]) -> impl Iterator<Item = (usize, &DriftStatus)> {
    drift.iter().enumerate().filter(|(_, d)| !d.glob && d.status != DriftStatus::Ok).map(|(i, d)| (i, &d.status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extraction::Symbol;
    use crate::idmap::{CounterIds, IdSource};

    fn world(modules: &[&str]) -> (Extraction, IdMap) {
        let mut ids = IdMap::new();
        let mut source = CounterIds::starting_at(1);
        let mut extraction = Extraction::default();
        for m in modules {
            extraction.modules.push((*m).to_string());
            ids.insert(ElementKey::module(*m), source.next_id().unwrap());
        }
        (extraction, ids)
    }

    fn with_symbol(extraction: &mut Extraction, ids: &mut IdMap, module: &str, name: &str, hash: u64, id: &str) {
        extraction.symbols.push(Symbol {
            module: module.into(),
            name: name.into(),
            kind: crate::SymbolKind::Function,
            body_hash: hash,
            file: None,
            lines: None,
            local_name: None,
        });
        ids.insert(ElementKey::symbol(module, name), Id::new(id).unwrap());
    }

    fn code_ref(path: &str, symbol: &str) -> CodeRef {
        CodeRef { codebase: None, path: path.into(), symbol: symbol.into() }
    }

    fn status(ids: &IdMap, extraction: &Extraction, anchored: &AnchoredRef) -> RefDrift {
        check_drift(ids, extraction, std::slice::from_ref(anchored), &[]).remove(0)
    }

    #[test]
    fn test_literal_path_with_glob_characters_is_not_a_glob() {
        let (extraction, ids) = world(&["src/pages/[id].ts", "src/pages/i.ts"]);
        let anchored = anchor(&ids, &extraction, code_ref("src/pages/[id].ts", "")).unwrap();
        assert_eq!(anchored.anchors.len(), 1);
        let got = status(&ids, &extraction, &anchored);
        assert_eq!(got, RefDrift { status: DriftStatus::Ok, glob: false });
    }

    #[test]
    fn test_glob_star_does_not_cross_directories() {
        let (extraction, ids) = world(&["src/a.ts", "src/b.ts", "src/deep/c.ts"]);
        let flat = anchor(&ids, &extraction, code_ref("src/*.ts", "")).unwrap();
        assert_eq!(flat.anchors.len(), 2);
        let deep = anchor(&ids, &extraction, code_ref("src/**/*.ts", "")).unwrap();
        assert_eq!(deep.anchors.len(), 3);
        assert!(status(&ids, &extraction, &flat).glob);
    }

    #[test]
    fn test_glob_with_symbol_matches_symbols_in_matching_modules() {
        let (mut extraction, mut ids) = world(&["src/a.ts", "src/b.ts"]);
        with_symbol(&mut extraction, &mut ids, "src/a.ts", "run", 1, "s1");
        let anchored = anchor(&ids, &extraction, code_ref("src/*.ts", "run")).unwrap();
        assert_eq!(anchored.anchors.len(), 1);
    }

    #[test]
    fn test_bad_glob_is_a_per_ref_result() {
        let (extraction, ids) = world(&["src/a.ts"]);
        assert!(matches!(anchor(&ids, &extraction, code_ref("src/[a.ts", "")), Err(Error::BadGlob { .. })));
        let good = anchor(&ids, &extraction, code_ref("src/a.ts", "")).unwrap();
        let bad = AnchoredRef { code_ref: code_ref("src/[a.ts", ""), anchors: vec![] };
        let got = check_drift(&ids, &extraction, &[bad, good], &[]);
        assert!(matches!(got[0].status, DriftStatus::Invalid { .. }));
        assert_eq!(got[1].status, DriftStatus::Ok);
    }

    #[test]
    fn test_drifted_when_body_hash_changes() {
        let (mut extraction, mut ids) = world(&["src/a.ts"]);
        with_symbol(&mut extraction, &mut ids, "src/a.ts", "run", 1, "s1");
        let anchored = anchor(&ids, &extraction, code_ref("src/a.ts", "run")).unwrap();
        assert_eq!(status(&ids, &extraction, &anchored).status, DriftStatus::Ok);
        extraction.symbols[0].body_hash = 2;
        assert_eq!(status(&ids, &extraction, &anchored).status, DriftStatus::Drifted);
    }

    #[test]
    fn test_missing_and_ambiguous() {
        let (extraction, ids) = world(&["src/a.ts", "src/b.ts"]);
        let gone = AnchoredRef {
            code_ref: code_ref("src/zzz.ts", ""),
            anchors: vec![Anchor { id: Id::new("n99").unwrap(), body_hash: None }],
        };
        assert_eq!(status(&ids, &extraction, &gone).status, DriftStatus::Missing { merged_into: None });
        let other = AnchoredRef {
            code_ref: code_ref("src/a.ts", ""),
            anchors: vec![Anchor { id: Id::new("n2").unwrap(), body_hash: None }],
        };
        assert_eq!(status(&ids, &extraction, &other).status, DriftStatus::Ambiguous { found: 1, anchored: 1 });
    }

    #[test]
    fn test_source_file_of_a_package_module_resolves_as_the_module() {
        let (mut extraction, mut ids) = world(&["svc/store", "src/a.ts"]);
        with_symbol(&mut extraction, &mut ids, "svc/store", "Open", 1, "s1");
        extraction.sources.insert("svc/store/db.go".into(), "svc/store".into());
        let module = anchor(&ids, &extraction, code_ref("svc/store/db.go", "")).unwrap();
        assert_eq!(module.anchors, anchor(&ids, &extraction, code_ref("svc/store", "")).unwrap().anchors);
        assert_eq!(module.anchors.len(), 1);
        let symbol = anchor(&ids, &extraction, code_ref("svc/store/db.go", "Open")).unwrap();
        assert_eq!(symbol.anchors, anchor(&ids, &extraction, code_ref("svc/store", "Open")).unwrap().anchors);
        assert_eq!(symbol.anchors[0].body_hash, Some(1));
        assert_eq!(status(&ids, &extraction, &symbol).status, DriftStatus::Ok);
        let unknown = anchor(&ids, &extraction, code_ref("svc/store/other.go", "")).unwrap();
        assert!(unknown.anchors.is_empty());
    }

    #[test]
    fn test_modules_that_are_files_resolve_without_sources() {
        let (mut extraction, mut ids) = world(&["src/a.ts"]);
        with_symbol(&mut extraction, &mut ids, "src/a.ts", "run", 1, "s1");
        assert!(extraction.sources.is_empty());
        assert_eq!(anchor(&ids, &extraction, code_ref("src/a.ts", "run")).unwrap().anchors.len(), 1);
        assert!(anchor(&ids, &extraction, code_ref("src/b.ts", "run")).unwrap().anchors.is_empty());
    }

    fn go_symbol(extraction: &mut Extraction, ids: &mut IdMap, file: &str, id: &str) {
        extraction.symbols.push(Symbol {
            module: "store".into(),
            name: "Limit".into(),
            kind: crate::SymbolKind::Function,
            body_hash: 1,
            file: Some(file.into()),
            lines: None,
            local_name: None,
        });
        extraction.sources.insert(file.into(), "store".into());
        ids.insert(ElementKey::symbol("store", "Limit"), Id::new(id).unwrap());
    }

    #[test]
    fn test_moved_go_symbol_targets_its_new_defining_file() {
        let (mut before, mut ids) = world(&["store"]);
        go_symbol(&mut before, &mut ids, "store/limits.go", "s1");
        let anchored = anchor(&ids, &before, code_ref("store/limits.go", "Limit")).unwrap();
        let (mut after, _) = world(&["store"]);
        go_symbol(&mut after, &mut ids, "store/limit.go", "s1");
        let got = status(&ids, &after, &anchored).status;
        assert_eq!(got, DriftStatus::Moved { targets: vec![code_ref("store/limit.go", "Limit")], probable: false });
    }

    #[test]
    fn test_moved_go_module_file_ref_targets_the_package() {
        let (mut before, mut ids) = world(&["store"]);
        go_symbol(&mut before, &mut ids, "store/limits.go", "s1");
        let anchored = anchor(&ids, &before, code_ref("store/limits.go", "")).unwrap();
        let (mut after, _) = world(&["store"]);
        go_symbol(&mut after, &mut ids, "store/limit.go", "s1");
        let got = status(&ids, &after, &anchored).status;
        assert_eq!(got, DriftStatus::Moved { targets: vec![code_ref("store", "")], probable: false });
    }

    #[test]
    fn test_moved_file_less_symbol_targets_its_module() {
        let (mut before, mut ids) = world(&["src/a.ts"]);
        with_symbol(&mut before, &mut ids, "src/a.ts", "run", 1, "s1");
        let anchored = anchor(&ids, &before, code_ref("src/a.ts", "run")).unwrap();
        let (mut after, mut ids2) = world(&["src/b.ts"]);
        with_symbol(&mut after, &mut ids2, "src/b.ts", "run", 1, "s1");
        let got = status(&ids2, &after, &anchored).status;
        assert_eq!(got, DriftStatus::Moved { targets: vec![code_ref("src/b.ts", "run")], probable: false });
    }
}
