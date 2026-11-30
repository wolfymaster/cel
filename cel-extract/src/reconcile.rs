use std::collections::{BTreeMap, HashMap, HashSet};

use cel_core::Id;
use serde::{Deserialize, Serialize};

use crate::config::ReconcileConfig;
use crate::error::Error;
use crate::extraction::{Extraction, Symbol};
use crate::idmap::{ElementKey, IdMap, IdSource};
use crate::renames::Rename;
use crate::review::{Candidate, ReviewItem, ReviewKind, ReviewQueue};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// Carried through a git rename.
    FileMoved,
    /// Carried because most symbols came from a vanished module.
    ModuleLineage,
    /// New module whose symbols mostly came from a surviving one.
    ModuleSplit,
    /// Vanished module whose symbols went to one place.
    ModuleMerged,
    ModuleRemoved,
    ModuleAdded,
    /// Same module, same body hash, new name.
    SymbolRenamed,
    /// Other module, same body hash.
    SymbolMoved,
    /// Several equal-hash candidates; nothing carried.
    SymbolAmbiguous,
    SymbolRemoved,
    SymbolAdded,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileEvent {
    pub kind: EventKind,
    /// The id the event is about; absent for ambiguous matches, which carry nothing.
    pub id: Option<Id>,
    pub from: Vec<ElementKey>,
    pub to: Option<ElementKey>,
    /// True when a human should confirm; such events also appear in the review queue.
    pub probable: bool,
}

/// An import edge between element ids, so edges follow elements through renames.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct IdEdge {
    pub from: Id,
    pub to: Id,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reconciled {
    pub ids: IdMap,
    pub edges: Vec<IdEdge>,
    pub events: Vec<ReconcileEvent>,
    pub review: ReviewQueue,
}

struct PrevSym<'a> {
    id: Id,
    module: &'a str,
    name: &'a str,
    hash: u64,
}

/// A whole-number percentage, 0..=100, as stored in review scores.
fn percent(part: usize, whole: usize) -> Result<u8, Error> {
    let value = part.saturating_mul(100) / whole.max(1);
    u8::try_from(value).ok().filter(|v| *v <= 100).ok_or(Error::ScoreOutOfRange(value))
}

/// The module with the largest share of `tally`, when that share reaches `min_percent` of
/// `total`. Ties break by path so the result is deterministic. Returns the share too.
fn majority<'a>(
    tally: &HashMap<&'a str, usize>,
    total: usize,
    min_percent: u8,
) -> Result<Option<(&'a str, u8)>, Error> {
    let Some((path, count)) = tally.iter().map(|(p, c)| (*p, *c)).max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(a.0)))
    else {
        return Ok(None);
    };
    if total == 0 || count.saturating_mul(100) < total.saturating_mul(usize::from(min_percent)) {
        return Ok(None);
    }
    Ok(Some((path, percent(count, total)?)))
}

/// Carries stable ids from the previous extraction to the new one.
///
/// Order of evidence: same path, then git renames, then symbol names inside carried modules,
/// then body hashes across modules, then symbol lineage for modules git could not match.
/// Anything that rests on content similarity alone is `probable` and queued for review.
pub fn reconcile(
    prev: &Extraction,
    prev_ids: &IdMap,
    next: &Extraction,
    renames: &[Rename],
    config: &ReconcileConfig,
    source: &mut dyn IdSource,
) -> Result<Reconciled, Error> {
    config.validate()?;
    if prev.hash_scheme != next.hash_scheme {
        return Err(Error::HashSchemeMismatch { prev: prev.hash_scheme, next: next.hash_scheme });
    }
    prev_ids.validate()?;
    let lookup = |key: ElementKey| prev_ids.get(&key).cloned().ok_or(Error::MissingId(key));

    let mut prev_mod_ids: HashMap<&str, Id> = HashMap::new();
    for m in &prev.modules {
        prev_mod_ids.insert(m, lookup(ElementKey::module(m))?);
    }
    let mut prev_syms: Vec<PrevSym> = Vec::new();
    for s in &prev.symbols {
        let id = lookup(ElementKey::symbol(&s.module, &s.name))?;
        prev_syms.push(PrevSym { id, module: &s.module, name: &s.name, hash: s.body_hash });
    }

    let mut events: Vec<ReconcileEvent> = Vec::new();
    let mut review: Vec<ReviewItem> = Vec::new();
    let files: HashSet<&str> = next.modules.iter().map(String::as_str).collect();
    let usable: Vec<&Rename> = renames.iter().filter(|r| r.similarity >= config.min_git_similarity).collect();
    let renamed_from: HashMap<&str, &str> = usable.iter().map(|r| (r.to.as_str(), r.from.as_str())).collect();
    let renamed_away: HashSet<&str> = usable.iter().map(|r| r.from.as_str()).collect();
    let mut claimed: HashSet<Id> = HashSet::new();
    let mut mod_id: HashMap<&str, Id> = HashMap::new();
    let mut old_path_of: HashMap<&str, &str> = HashMap::new();

    // 1. Modules at the same path, or moved by git.
    for p in next.modules.iter().map(String::as_str) {
        let old = match renamed_from.get(p) {
            Some(old) => Some(*old),
            None if renamed_away.contains(p) => None,
            None => Some(p),
        };
        let Some(old) = old else { continue };
        let Some(id) = prev_mod_ids.get(old) else { continue };
        let survives_elsewhere = old != p && files.contains(old) && !renamed_away.contains(old);
        if claimed.contains(id) || survives_elsewhere {
            continue;
        }
        claimed.insert(id.clone());
        mod_id.insert(p, id.clone());
        old_path_of.insert(p, old);
        if old != p {
            events.push(ReconcileEvent {
                kind: EventKind::FileMoved,
                id: Some(id.clone()),
                from: vec![ElementKey::module(old)],
                to: Some(ElementKey::module(p)),
                probable: false,
            });
        }
    }
    let origin_module = |module: &str| -> String { old_path_of.get(module).map_or(module, |old| old).to_string() };

    // 2. Symbols: same name in a carried module, then body hashes.
    let mut sym_id: HashMap<(&str, &str), Id> = HashMap::new();
    let mut origin: HashMap<(&str, &str), &str> = HashMap::new();
    let mut claimed_sym: HashSet<Id> = HashSet::new();
    for s in &next.symbols {
        let Some(old) = old_path_of.get(s.module.as_str()) else { continue };
        if let Some(id) = prev_ids.get(&ElementKey::symbol(*old, &s.name)) {
            sym_id.insert((&s.module, &s.name), id.clone());
            origin.insert((&s.module, &s.name), old);
            claimed_sym.insert(id.clone());
        }
    }
    let mut new_by_hash: BTreeMap<u64, Vec<&Symbol>> = BTreeMap::new();
    for s in next.symbols.iter().filter(|s| !sym_id.contains_key(&(s.module.as_str(), s.name.as_str()))) {
        new_by_hash.entry(s.body_hash).or_default().push(s);
    }
    let mut prev_by_hash: HashMap<u64, Vec<&PrevSym>> = HashMap::new();
    for p in prev_syms.iter().filter(|p| !claimed_sym.contains(&p.id)) {
        prev_by_hash.entry(p.hash).or_default().push(p);
    }
    for (hash, us) in &new_by_hash {
        let ps = prev_by_hash.get(hash).map(Vec::as_slice).unwrap_or_default();
        let mut pairs: Vec<(&Symbol, &PrevSym)> = Vec::new();
        if us.len() == 1 && ps.len() == 1 {
            pairs.push((us[0], ps[0]));
        } else if !ps.is_empty() {
            for u in us {
                let home = origin_module(&u.module);
                let same: Vec<&&PrevSym> = ps.iter().filter(|p| p.module == home).collect();
                let rivals = us.iter().filter(|v| origin_module(&v.module) == home).count();
                if let ([only], 1) = (same.as_slice(), rivals) {
                    pairs.push((u, **only));
                } else {
                    let candidates: Vec<Candidate> = ps
                        .iter()
                        .map(|p| Candidate { from: ElementKey::symbol(p.module, p.name), id: p.id.clone() })
                        .collect();
                    let score = percent(1, candidates.len())?;
                    let to = ElementKey::symbol(&u.module, &u.name);
                    events.push(ReconcileEvent {
                        kind: EventKind::SymbolAmbiguous,
                        id: None,
                        from: candidates.iter().map(|c| c.from.clone()).collect(),
                        to: Some(to.clone()),
                        probable: true,
                    });
                    review.push(ReviewItem::new(ReviewKind::Ambiguous, to, candidates, score));
                }
            }
        }
        for (u, p) in pairs {
            sym_id.insert((&u.module, &u.name), p.id.clone());
            origin.insert((&u.module, &u.name), p.module);
            claimed_sym.insert(p.id.clone());
            let same_module = origin_module(&u.module) == p.module;
            let (kind, score) = if same_module {
                (EventKind::SymbolRenamed, config.symbol_rename_score)
            } else {
                (EventKind::SymbolMoved, config.symbol_move_score)
            };
            let from = ElementKey::symbol(p.module, p.name);
            let to = ElementKey::symbol(&u.module, &u.name);
            events.push(ReconcileEvent {
                kind,
                id: Some(p.id.clone()),
                from: vec![from.clone()],
                to: Some(to.clone()),
                probable: true,
            });
            review.push(ReviewItem::new(
                ReviewKind::ProbableRename,
                to,
                vec![Candidate { from, id: p.id.clone() }],
                score,
            ));
        }
    }

    // 3. Modules git could not match: lineage by symbols, else new.
    let mut syms_of: HashMap<&str, Vec<&Symbol>> = HashMap::new();
    for s in &next.symbols {
        syms_of.entry(&s.module).or_default().push(s);
    }
    for p in next.modules.iter().map(String::as_str) {
        if mod_id.contains_key(p) {
            continue;
        }
        let mine = syms_of.get(p).map(Vec::as_slice).unwrap_or_default();
        let mut tally: HashMap<&str, usize> = HashMap::new();
        for s in mine {
            if let Some(o) = origin.get(&(s.module.as_str(), s.name.as_str())) {
                *tally.entry(o).or_default() += 1;
            }
        }
        let src = majority(&tally, mine.len(), config.lineage_share_percent)?;
        let src_id = src.and_then(|(path, share)| prev_mod_ids.get(path).map(|id| (path, share, id)));
        let to = ElementKey::module(p);
        match src_id {
            Some((path, share, id)) if !files.contains(path) && !claimed.contains(id) => {
                claimed.insert(id.clone());
                mod_id.insert(p, id.clone());
                let from = ElementKey::module(path);
                events.push(ReconcileEvent {
                    kind: EventKind::ModuleLineage,
                    id: Some(id.clone()),
                    from: vec![from.clone()],
                    to: Some(to.clone()),
                    probable: true,
                });
                review.push(ReviewItem::new(
                    ReviewKind::ProbableRename,
                    to,
                    vec![Candidate { from, id: id.clone() }],
                    share,
                ));
            }
            _ => {
                let id = source.next_id()?;
                mod_id.insert(p, id.clone());
                match src_id {
                    Some((path, share, src_id)) => {
                        let from = ElementKey::module(path);
                        events.push(ReconcileEvent {
                            kind: EventKind::ModuleSplit,
                            id: Some(id),
                            from: vec![from.clone()],
                            to: Some(to.clone()),
                            probable: true,
                        });
                        review.push(ReviewItem::new(
                            ReviewKind::Split,
                            to,
                            vec![Candidate { from, id: src_id.clone() }],
                            share,
                        ));
                    }
                    None => events.push(ReconcileEvent {
                        kind: EventKind::ModuleAdded,
                        id: Some(id),
                        from: vec![],
                        to: Some(to),
                        probable: false,
                    }),
                }
            }
        }
    }

    // 4. Removals and merges.
    let mut went_to: HashMap<&str, HashMap<&str, usize>> = HashMap::new();
    for ((new_module, _), prev_module) in &origin {
        *went_to.entry(prev_module).or_default().entry(new_module).or_default() += 1;
    }
    let mut total: HashMap<&str, usize> = HashMap::new();
    for p in &prev_syms {
        *total.entry(p.module).or_default() += 1;
    }
    for m in &prev.modules {
        let id = prev_mod_ids.get(m.as_str()).ok_or_else(|| Error::MissingId(ElementKey::module(m)))?;
        if claimed.contains(id) {
            continue;
        }
        let empty = HashMap::new();
        let dest = majority(
            went_to.get(m.as_str()).unwrap_or(&empty),
            total.get(m.as_str()).copied().unwrap_or(0),
            config.lineage_share_percent,
        )?;
        let from = ElementKey::module(m);
        match dest {
            Some((path, share)) => {
                let to = ElementKey::module(path);
                events.push(ReconcileEvent {
                    kind: EventKind::ModuleMerged,
                    id: Some(id.clone()),
                    from: vec![from.clone()],
                    to: Some(to.clone()),
                    probable: true,
                });
                review.push(ReviewItem::new(ReviewKind::Merge, to, vec![Candidate { from, id: id.clone() }], share));
            }
            None => events.push(ReconcileEvent {
                kind: EventKind::ModuleRemoved,
                id: Some(id.clone()),
                from: vec![from],
                to: None,
                probable: false,
            }),
        }
    }
    for p in prev_syms.iter().filter(|p| !claimed_sym.contains(&p.id)) {
        events.push(ReconcileEvent {
            kind: EventKind::SymbolRemoved,
            id: Some(p.id.clone()),
            from: vec![ElementKey::symbol(p.module, p.name)],
            to: None,
            probable: false,
        });
    }

    // 5. Assemble.
    let mut ids = IdMap::new();
    for p in next.modules.iter().map(String::as_str) {
        let id = mod_id.get(p).cloned().ok_or_else(|| Error::MissingId(ElementKey::module(p)))?;
        ids.insert(ElementKey::module(p), id);
    }
    for s in &next.symbols {
        let to = ElementKey::symbol(&s.module, &s.name);
        let id = match sym_id.get(&(s.module.as_str(), s.name.as_str())) {
            Some(id) => id.clone(),
            None => {
                let id = source.next_id()?;
                events.push(ReconcileEvent {
                    kind: EventKind::SymbolAdded,
                    id: Some(id.clone()),
                    from: vec![],
                    to: Some(to.clone()),
                    probable: false,
                });
                id
            }
        };
        ids.insert(to, id);
    }
    let mut edges = Vec::with_capacity(next.imports.len());
    for e in &next.imports {
        let end = |path: &str| mod_id.get(path).cloned().ok_or_else(|| Error::MissingId(ElementKey::module(path)));
        edges.push(IdEdge { from: end(&e.from)?, to: end(&e.to)? });
    }
    edges.sort();
    ids.validate()?;
    review.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
    Ok(Reconciled { ids, edges, events, review: ReviewQueue { items: review } })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extraction::SymbolKind;
    use crate::idmap::CounterIds;
    use crate::review::{Decision, ReviewKind, apply_decision};

    type World = (Extraction, IdMap);

    /// Builds an extraction from `(module, [(symbol, body hash)])` and mints ids for it.
    fn world(modules: &[(&str, &[(&str, u64)])], source: &mut CounterIds) -> World {
        let mut extraction = Extraction::default();
        let mut ids = IdMap::new();
        for (module, symbols) in modules {
            extraction.modules.push((*module).to_string());
            ids.insert(ElementKey::module(*module), source.next_id().unwrap());
            for (name, hash) in *symbols {
                extraction.symbols.push(Symbol {
                    module: (*module).to_string(),
                    name: (*name).to_string(),
                    kind: SymbolKind::Function,
                    body_hash: *hash,
                    file: None,
                    lines: None,
                    local_name: None,
                });
                ids.insert(ElementKey::symbol(*module, *name), source.next_id().unwrap());
            }
        }
        (extraction, ids)
    }

    fn next_of(modules: &[(&str, &[(&str, u64)])]) -> Extraction {
        world(modules, &mut CounterIds::starting_at(1)).0
    }

    fn run(prev: &World, next: &Extraction, renames: &[Rename]) -> Reconciled {
        reconcile(&prev.0, &prev.1, next, renames, &ReconcileConfig::default(), &mut CounterIds::starting_at(100))
            .unwrap()
    }

    fn key(raw: &str) -> ElementKey {
        raw.parse().unwrap()
    }

    fn kinds(r: &Reconciled) -> Vec<EventKind> {
        r.events.iter().map(|e| e.kind).collect()
    }

    #[test]
    fn test_module_lineage_without_git_data_is_a_probable_rename() {
        let prev = world(&[("a.ts", &[("x", 1), ("y", 2)])], &mut CounterIds::starting_at(1));
        let next = next_of(&[("b.ts", &[("x", 1), ("y", 2)])]);
        let got = run(&prev, &next, &[]);
        assert_eq!(got.ids.get(&key("b.ts")), prev.1.get(&key("a.ts")));
        assert!(kinds(&got).contains(&EventKind::ModuleLineage));
        let item = got.review.items.iter().find(|i| i.to == key("b.ts")).expect("module item");
        assert_eq!((item.kind, item.score), (ReviewKind::ProbableRename, 100));
        assert_eq!(item.candidates[0].from, key("a.ts"));
    }

    #[test]
    fn test_split_and_merge_are_queued() {
        let prev = world(&[("a.ts", &[("x", 1), ("y", 2), ("z", 3)])], &mut CounterIds::starting_at(1));
        let split = run(&prev, &next_of(&[("a.ts", &[("x", 1)]), ("b.ts", &[("y", 2), ("z", 3)])]), &[]);
        assert!(kinds(&split).contains(&EventKind::ModuleSplit));
        let item = split.review.items.iter().find(|i| i.kind == ReviewKind::Split).expect("split item");
        assert_eq!((item.to.clone(), item.candidates[0].from.clone(), item.score), (key("b.ts"), key("a.ts"), 100));
        assert_ne!(split.ids.get(&key("b.ts")), prev.1.get(&key("a.ts")), "the new half gets a fresh id");

        let prev = world(&[("a.ts", &[("x", 1)]), ("b.ts", &[("y", 2)])], &mut CounterIds::starting_at(1));
        let merge = run(&prev, &next_of(&[("a.ts", &[("x", 1), ("y", 2)])]), &[]);
        assert!(kinds(&merge).contains(&EventKind::ModuleMerged));
        let item = merge.review.items.iter().find(|i| i.kind == ReviewKind::Merge).expect("merge item");
        assert_eq!((item.to.clone(), item.candidates[0].from.clone()), (key("a.ts"), key("b.ts")));
    }

    #[test]
    fn test_ambiguous_match_is_queued_and_accepting_hands_over_the_id() {
        let prev = world(&[("a.ts", &[("f", 7)]), ("c.ts", &[("g", 7)])], &mut CounterIds::starting_at(1));
        let next = next_of(&[("b.ts", &[("k", 7)])]);
        let mut got = run(&prev, &next, &[]);
        assert!(kinds(&got).contains(&EventKind::SymbolAmbiguous));
        let item = got.review.items.iter().find(|i| i.kind == ReviewKind::Ambiguous).expect("ambiguous item");
        assert_eq!((item.to.clone(), item.score, item.candidates.len()), (key("b.ts#k"), 50, 2));
        let (item_id, chosen) = (item.id.clone(), item.candidates[1].clone());
        assert_eq!(chosen.from, key("c.ts#g"));
        assert_ne!(got.ids.get(&key("b.ts#k")), Some(&chosen.id), "nothing is carried before review");

        apply_decision(
            &mut got.review,
            &mut got.ids,
            &item_id,
            Decision::Accept { candidate: 1 },
            &mut CounterIds::starting_at(500),
        )
        .unwrap();
        assert_eq!(got.ids.get(&key("b.ts#k")), Some(&chosen.id));
        got.ids.validate().unwrap();
    }

    #[test]
    fn test_git_renames_below_the_similarity_floor_are_ignored() {
        let prev = world(&[("a.ts", &[])], &mut CounterIds::starting_at(1));
        let next = next_of(&[("b.ts", &[])]);
        let weak = [Rename { from: "a.ts".into(), to: "b.ts".into(), similarity: 49 }];
        assert_eq!(run(&prev, &next, &weak).ids.get(&key("b.ts")).map(Id::as_str), Some("n100"));
        let strong = [Rename { from: "a.ts".into(), to: "b.ts".into(), similarity: 50 }];
        assert_eq!(run(&prev, &next, &strong).ids.get(&key("b.ts")), prev.1.get(&key("a.ts")));
    }

    #[test]
    fn test_reconcile_refuses_inconsistent_input() {
        let prev = world(&[("a.ts", &[("x", 1)])], &mut CounterIds::starting_at(1));
        let next = next_of(&[("a.ts", &[("x", 1)])]);
        let config = ReconcileConfig::default();
        let go = |prev: &Extraction, ids: &IdMap, next: &Extraction, config: &ReconcileConfig| {
            reconcile(prev, ids, next, &[], config, &mut CounterIds::starting_at(100))
        };

        let mut missing = IdMap::new();
        for (k, id) in prev.1.iter().filter(|(k, _)| **k != key("a.ts#x")) {
            missing.insert(k.clone(), id.clone());
        }
        assert!(matches!(go(&prev.0, &missing, &next, &config), Err(Error::MissingId(k)) if k == key("a.ts#x")));

        let dup: IdMap = serde_json::from_str(r#"{"a.ts":"n1","a.ts#x":"n1"}"#).unwrap();
        assert!(matches!(go(&prev.0, &dup, &next, &config), Err(Error::DuplicateId { .. })));

        let bad = ReconcileConfig { symbol_move_score: 101, ..config.clone() };
        assert!(matches!(go(&prev.0, &prev.1, &next, &bad), Err(Error::InvalidConfig(_))));

        let mut other_scheme = next.clone();
        other_scheme.hash_scheme += 1;
        assert!(matches!(go(&prev.0, &prev.1, &other_scheme, &config), Err(Error::HashSchemeMismatch { .. })));
    }

    #[test]
    fn test_review_queue_is_sorted_by_score_then_id() {
        let prev = world(&[("a.ts", &[("x", 1), ("y", 2)]), ("c.ts", &[("p", 3)])], &mut CounterIds::starting_at(1));
        let next = next_of(&[("a.ts", &[("x2", 1), ("y", 2)]), ("c.ts", &[("p2", 3)])]);
        let got = run(&prev, &next, &[]);
        assert_eq!(got.review.items.len(), 2);
        let scores: Vec<u8> = got.review.items.iter().map(|i| i.score).collect();
        assert_eq!(scores, [90, 90]);
        assert!(got.review.items[0].id < got.review.items[1].id);
    }

    #[test]
    fn test_majority_thresholds_and_ties() {
        let tally = |pairs: &[(&'static str, usize)]| pairs.iter().copied().collect::<HashMap<&str, usize>>();
        type Case<'a> = (&'a str, HashMap<&'a str, usize>, usize, u8, Option<(&'a str, u8)>);
        let cases: [Case; 7] = [
            ("empty tally", tally(&[]), 3, 50, None),
            ("zero total", tally(&[("a", 1)]), 0, 50, None),
            ("exactly at threshold", tally(&[("a", 2)]), 4, 50, Some(("a", 50))),
            ("just below threshold", tally(&[("a", 1)]), 3, 50, None),
            ("tie goes to the smaller path", tally(&[("b", 2), ("a", 2)]), 4, 50, Some(("a", 50))),
            ("largest wins", tally(&[("a", 1), ("b", 3)]), 4, 50, Some(("b", 75))),
            ("full share", tally(&[("a", 4)]), 4, 100, Some(("a", 100))),
        ];
        for (name, tally, total, min, want) in cases {
            assert_eq!(majority(&tally, total, min).unwrap(), want, "{name}");
        }
    }

    #[test]
    fn test_percent_rejects_impossible_shares() {
        assert_eq!(percent(1, 3).unwrap(), 33);
        assert!(matches!(percent(3, 1), Err(Error::ScoreOutOfRange(300))));
    }
}
