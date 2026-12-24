mod common;

use std::collections::HashMap;
use std::sync::OnceLock;

use cel_core::CodeRef;
use cel_extract::{
    AnchoredRef, CounterIds, Decision, DriftStatus, ElementKey, EventKind, Extraction, GitRenames, IdMap,
    ReconcileConfig, Reconciled, Registry, RenameSource, actionable, anchor, apply_decision, check_drift,
    read_snapshot, reconcile,
};
use common::{STEP_NAMES, apply_step, commit_all, init_repo};

struct Step {
    extraction: Extraction,
    reconciled: Reconciled,
    drift: Vec<cel_extract::RefDrift>,
}

fn history() -> &'static [Step] {
    static HISTORY: OnceLock<Vec<Step>> = OnceLock::new();
    HISTORY.get_or_init(build_history)
}

fn code_ref(path: &str, symbol: &str) -> CodeRef {
    CodeRef { codebase: None, path: path.to_string(), symbol: symbol.to_string() }
}

fn build_history() -> Vec<Step> {
    let dir = tempfile::tempdir().expect("temp dir");
    init_repo(dir.path());
    let renames = GitRenames::new(dir.path());
    let registry = Registry::standard();
    let config = ReconcileConfig::default();
    let mut source = CounterIds::starting_at(1);
    let mut prev: Option<(String, Extraction, IdMap)> = None;
    let mut refs: Vec<AnchoredRef> = Vec::new();
    let mut steps = Vec::new();
    for (i, name) in STEP_NAMES.iter().enumerate() {
        apply_step(i, dir.path());
        let sha = commit_all(dir.path(), name);
        let read = read_snapshot(dir.path(), &registry.specs()).expect("snapshot");
        assert!(read.skipped.is_empty(), "{:?}", read.skipped);
        let snapshot = read.snapshot;
        let extraction = registry.extract(&snapshot).expect("extract").extraction;
        let reconciled = match &prev {
            None => reconcile(&Extraction::default(), &IdMap::new(), &extraction, &[], &config, &mut source)
                .expect("first reconcile"),
            Some((prev_sha, prev_extraction, prev_ids)) => {
                let moved = renames.renames(prev_sha, &sha).expect("git renames");
                reconcile(prev_extraction, prev_ids, &extraction, &moved, &config, &mut source).expect("reconcile")
            }
        };
        if i == 0 {
            // A login module, B formatMoney, C lerp, D util glob, E b2, F t2a, G tiny2 module, H tiny1 module
            let specs = [
                ("src/auth/login.ts", ""),
                ("src/util/format.ts", "formatMoney"),
                ("src/util/mathx.ts", "lerp"),
                ("src/util/*.ts", ""),
                ("src/util/bigutil.ts", "b2"),
                ("src/util/tiny2.ts", "t2a"),
                ("src/util/tiny2.ts", ""),
                ("src/util/tiny1.ts", ""),
            ];
            refs = specs
                .iter()
                .map(|(p, s)| anchor(&reconciled.ids, &extraction, code_ref(p, s)).expect("anchor"))
                .collect();
        }
        let drift = check_drift(&reconciled.ids, &extraction, &refs, &reconciled.events);
        prev = Some((sha, extraction.clone(), reconciled.ids.clone()));
        steps.push(Step { extraction, reconciled, drift });
    }
    steps
}

fn key(raw: &str) -> ElementKey {
    raw.parse().expect("valid key")
}

/// Where a previous key should end up.
enum Want {
    At(&'static str),
    Gone,
    /// Git decides which merged module "becomes" the target; either answer is right as long as
    /// the carried id never lands anywhere else.
    AtOrGone(&'static str),
}

fn truth(step: usize) -> Vec<(String, Want)> {
    let sym = |module: &str, name: &str| format!("{module}#{name}");
    match step {
        1 => vec![
            ("src/util/format.ts".into(), Want::At("src/util/formatting.ts")),
            (sym("src/util/format.ts", "formatDate"), Want::At("src/util/formatting.ts#formatDate")),
            (sym("src/util/format.ts", "formatMoney"), Want::At("src/util/formatting.ts#formatMoney")),
        ],
        2 => {
            let mut v = vec![("src/auth/login.ts".to_string(), Want::At("src/core/auth/login.ts"))];
            for (name, to) in [
                ("login", "src/core/auth/login.ts#login"),
                ("logout", "src/core/auth/login.ts#logout"),
                ("Session", "src/core/auth/login.ts#Session"),
            ] {
                v.push((sym("src/auth/login.ts", name), Want::At(to)));
            }
            v
        }
        3 => vec![(sym("src/util/formatting.ts", "formatMoney"), Want::At("src/util/formatting.ts#formatCurrency"))],
        4 => vec![(sym("src/util/mathx.ts", "lerp"), Want::Gone)],
        5 => {
            [("b1", "src/util/bigutil_b.ts#b1"), ("b2", "src/util/bigutil_b.ts#b2"), ("b3", "src/util/bigutil_b.ts#b3")]
                .into_iter()
                .map(|(name, to)| (sym("src/util/bigutil.ts", name), Want::At(to)))
                .collect()
        }
        6 => vec![
            ("src/util/tiny1.ts".into(), Want::AtOrGone("src/util/tiny.ts")),
            ("src/util/tiny2.ts".into(), Want::AtOrGone("src/util/tiny.ts")),
            (sym("src/util/tiny1.ts", "t1a"), Want::At("src/util/tiny.ts#t1a")),
            (sym("src/util/tiny1.ts", "t1b"), Want::At("src/util/tiny.ts#t1b")),
            (sym("src/util/tiny2.ts", "t2a"), Want::At("src/util/tiny.ts#t2a")),
            (sym("src/util/tiny2.ts", "t2b"), Want::At("src/util/tiny.ts#t2b")),
        ],
        8 => vec![(sym("src/util/strx.ts", "slugify"), Want::At("src/util/strx.ts#toSlug"))],
        _ => vec![],
    }
}

/// Human truth the heuristic is known to miss: a rename combined with a body edit in one commit
/// changes both name and hash, so there is no evidence to link them.
const KNOWN_MISSES: [(usize, &str); 1] = [(8, "src/util/strx.ts#slugify")];

/// Correct carries over the eight transitions, as printed by the TypeScript spike's summary test
/// (215 correct, 1 lost, 0 wrong). The one loss is `KNOWN_MISSES`, counted separately here.
const CORRECT_CARRIES: usize = 215;

#[derive(Default, Debug)]
struct Tally {
    correct: usize,
    known_miss: usize,
    wrong: Vec<String>,
    unexpected_lost: Vec<String>,
}

fn score_all() -> Tally {
    let steps = history();
    let mut tally = Tally::default();
    for i in 1..steps.len() {
        let table: HashMap<ElementKey, Want> = truth(i).into_iter().map(|(k, w)| (key(&k), w)).collect();
        for (prev_key, id) in steps[i - 1].reconciled.ids.iter() {
            let got = steps[i].reconciled.ids.key_of(id);
            let ok = match table.get(prev_key) {
                None => got == Some(prev_key),
                Some(Want::At(to)) => got.map(ToString::to_string).as_deref() == Some(*to),
                Some(Want::Gone) => got.is_none(),
                Some(Want::AtOrGone(to)) => got.is_none_or(|g| g.to_string() == *to),
            };
            let label = format!("{i}:{prev_key} -> {got:?}");
            if ok {
                tally.correct += 1;
            } else if KNOWN_MISSES.contains(&(i, prev_key.to_string().as_str())) && got.is_none() {
                tally.known_miss += 1;
            } else if got.is_none() {
                tally.unexpected_lost.push(label);
            } else {
                tally.wrong.push(label);
            }
        }
    }
    tally
}

#[test]
fn test_carry_totals_match_the_spike() {
    let tally = score_all();
    assert!(tally.wrong.is_empty(), "wrong carries: {:?}", tally.wrong);
    assert!(tally.unexpected_lost.is_empty(), "lost: {:?}", tally.unexpected_lost);
    assert_eq!(tally.known_miss, 1, "the rename+edit miss is expected, exactly once");
    assert_eq!(tally.correct, CORRECT_CARRIES);
}

#[test]
fn test_carry_per_step_has_no_wrong_or_unexpected_loss() {
    // Same scoring as the totals test, reported per commit so a failure names its step.
    let tally = score_all();
    for (i, name) in STEP_NAMES.iter().enumerate().skip(1) {
        let prefix = format!("{i}:");
        let bad: Vec<_> = tally.wrong.iter().chain(&tally.unexpected_lost).filter(|l| l.starts_with(&prefix)).collect();
        assert!(bad.is_empty(), "{name}: {bad:?}");
    }
}

#[test]
fn test_events_per_step() {
    let table: [(usize, EventKind, &str); 8] = [
        (1, EventKind::FileMoved, "src/util/format.ts"),
        (2, EventKind::FileMoved, "src/auth/login.ts"),
        (3, EventKind::SymbolRenamed, "src/util/formatting.ts#formatMoney"),
        (4, EventKind::SymbolRemoved, "src/util/mathx.ts#lerp"),
        (5, EventKind::ModuleSplit, "src/util/bigutil.ts"),
        (5, EventKind::SymbolMoved, "src/util/bigutil.ts#b1"),
        (6, EventKind::ModuleMerged, ""),
        (7, EventKind::ModuleAdded, ""),
    ];
    for (i, kind, from) in table {
        let found = history()[i]
            .reconciled
            .events
            .iter()
            .any(|e| e.kind == kind && (from.is_empty() || e.from.contains(&key(from))));
        assert!(found, "{}: {kind:?} from {from:?}", STEP_NAMES[i]);
    }
}

#[test]
fn test_merge_keeps_exactly_one_id() {
    let steps = history();
    let survivors = ["src/util/tiny1.ts", "src/util/tiny2.ts"]
        .iter()
        .filter(|k| steps[6].reconciled.ids.key_of(steps[5].reconciled.ids.get(&key(k)).expect("id")).is_some())
        .count();
    assert_eq!(survivors, 1);
}

#[test]
fn test_symbol_rename_is_probable_not_remove_and_add() {
    let events = &history()[3].reconciled.events;
    assert!(events.iter().all(|e| e.kind != EventKind::SymbolRemoved));
    let renamed = events.iter().find(|e| e.kind == EventKind::SymbolRenamed).expect("rename event");
    assert!(renamed.probable);
    let item = history()[3]
        .reconciled
        .review
        .pending()
        .find(|i| i.to == key("src/util/formatting.ts#formatCurrency"))
        .expect("queued");
    assert_eq!(item.score, ReconcileConfig::default().symbol_rename_score);
}

#[test]
fn test_known_miss_rename_with_body_edit_degrades_to_remove_and_add() {
    // Known weakness, asserted so a future improvement shows up as a deliberate test change.
    let events = &history()[8].reconciled.events;
    assert!(events.iter().any(|e| e.kind == EventKind::SymbolRemoved && e.from == [key("src/util/strx.ts#slugify")]));
    assert!(events.iter().any(|e| e.kind == EventKind::SymbolAdded && e.to == Some(key("src/util/strx.ts#toSlug"))));
}

fn tag(status: &DriftStatus) -> &'static str {
    match status {
        DriftStatus::Ok => "ok",
        DriftStatus::Drifted => "drifted",
        DriftStatus::Moved { .. } => "moved",
        DriftStatus::Ambiguous { .. } => "ambiguous",
        DriftStatus::Missing { .. } => "missing",
        DriftStatus::Invalid { .. } => "invalid",
    }
}

#[test]
fn test_drift_per_step() {
    // Columns: A login, B formatMoney, C lerp, D util glob, E b2, F t2a, then G/H (tiny2/tiny1
    // modules) which are checked separately because a merge keeps only one of the two ids.
    let table: [[&str; 6]; 9] = [
        ["ok", "ok", "ok", "ok", "ok", "ok"],
        ["ok", "moved", "ok", "ok", "ok", "ok"],
        ["moved", "moved", "ok", "ok", "ok", "ok"],
        ["moved", "moved", "ok", "ok", "ok", "ok"],
        ["moved", "moved", "missing", "ok", "ok", "ok"],
        ["moved", "moved", "missing", "ambiguous", "moved", "ok"],
        ["moved", "moved", "missing", "ambiguous", "moved", "moved"],
        ["moved", "moved", "missing", "ambiguous", "moved", "moved"],
        ["moved", "moved", "missing", "ambiguous", "moved", "moved"],
    ];
    for (i, want) in table.iter().enumerate() {
        let got: Vec<_> = history()[i].drift.iter().map(|d| tag(&d.status)).collect();
        assert_eq!(&got[..6], want, "{}", STEP_NAMES[i]);
        let mut modules = [got[6], got[7]];
        if i >= 6 {
            modules.sort();
            assert_eq!(modules, ["missing", "moved"], "{}: merge leaves one survivor", STEP_NAMES[i]);
        } else {
            assert_eq!(modules, ["ok", "ok"], "{}", STEP_NAMES[i]);
        }
    }
}

#[test]
fn test_drift_moved_carries_the_reanchor_target() {
    let DriftStatus::Moved { targets, probable } = &history()[2].drift[0].status else {
        panic!("login ref should be moved");
    };
    assert_eq!(targets, &[code_ref("src/core/auth/login.ts", "")]);
    assert!(!probable, "a git rename is certain");
    let DriftStatus::Moved { targets, probable } = &history()[3].drift[1].status else {
        panic!("formatMoney ref should be moved");
    };
    assert_eq!(targets, &[code_ref("src/util/formatting.ts", "formatCurrency")]);
    assert!(probable, "a content-hash match needs review");
}

#[test]
fn test_drift_missing_after_merge_names_the_destination() {
    let steps = history();
    let missing = steps[6].drift[6..].iter().find_map(|d| match &d.status {
        DriftStatus::Missing { merged_into } => Some(merged_into.clone()),
        _ => None,
    });
    assert_eq!(missing, Some(Some(key("src/util/tiny.ts"))));
}

#[test]
fn test_glob_refs_stay_out_of_actionable_drift() {
    let steps = history();
    assert!(steps[5].drift[3].glob);
    assert_eq!(tag(&steps[5].drift[3].status), "ambiguous");
    assert!(actionable(&steps[5].drift).all(|(i, _)| i != 3));
    assert!(actionable(&steps[5].drift).any(|(i, _)| i == 4));
}

#[test]
fn test_drift_reports_body_changes() {
    let steps = history();
    let ids = &steps[0].reconciled.ids;
    let anchored = anchor(ids, &steps[0].extraction, code_ref("src/util/strx.ts", "slugify")).expect("anchor");
    let mut edited = steps[0].extraction.clone();
    edited.symbols.iter_mut().find(|s| s.name == "slugify").expect("slugify").body_hash ^= 1;
    let got = check_drift(ids, &edited, &[anchored], &[]);
    assert_eq!(got[0].status, DriftStatus::Drifted);
}

#[test]
fn test_ids_are_stable_and_unique() {
    let steps = history();
    for step in steps {
        step.reconciled.ids.validate().expect("unique ids");
    }
    let app = key("src/app.ts");
    assert_eq!(steps[0].reconciled.ids.get(&app), steps[8].reconciled.ids.get(&app));
}

#[test]
fn test_import_edges_follow_carried_ids() {
    let steps = history();
    let ids = &steps[2].reconciled.ids;
    let login = ids.get(&key("src/core/auth/login.ts")).expect("login id");
    let app = ids.get(&key("src/app.ts")).expect("app id");
    assert!(steps[2].reconciled.edges.iter().any(|e| &e.from == app && &e.to == login));
    let before = steps[0].reconciled.ids.get(&key("src/auth/login.ts")).expect("old login id");
    assert_eq!(before, login);
}

#[test]
fn test_history_has_no_unresolved_imports_or_syntax_errors() {
    for (i, step) in history().iter().enumerate() {
        assert!(step.extraction.unresolved.is_empty(), "{}", STEP_NAMES[i]);
        assert!(step.extraction.syntax_errors.is_empty(), "{}", STEP_NAMES[i]);
    }
}

#[test]
fn test_reconciling_an_unchanged_tree_changes_nothing() {
    let steps = history();
    let last = &steps[8];
    let again = reconcile(
        &last.extraction,
        &last.reconciled.ids,
        &last.extraction,
        &[],
        &ReconcileConfig::default(),
        &mut CounterIds::starting_at(1000),
    )
    .expect("reconcile");
    assert_eq!(again.ids, last.reconciled.ids);
    assert!(again.events.is_empty(), "{:?}", again.events);
    assert!(again.review.items.is_empty());
}

#[test]
fn test_rejecting_a_review_item_gives_the_new_key_a_fresh_id() {
    let step = &history()[3];
    let mut queue = step.reconciled.review.clone();
    let mut ids = step.reconciled.ids.clone();
    let to = key("src/util/formatting.ts#formatCurrency");
    let item_id = queue.pending().find(|i| i.to == to).expect("queued").id.clone();
    let carried = ids.get(&to).expect("carried id").clone();
    apply_decision(&mut queue, &mut ids, &item_id, Decision::Reject, &mut CounterIds::starting_at(5000))
        .expect("decide");
    assert_ne!(ids.get(&to), Some(&carried));
    ids.validate().expect("still unique");
}

#[test]
fn test_review_queues_are_ordered_by_score_then_id() {
    for (i, step) in history().iter().enumerate() {
        let items = &step.reconciled.review.items;
        let sorted = items
            .windows(2)
            .all(|w| (std::cmp::Reverse(w[0].score), &w[0].id) <= (std::cmp::Reverse(w[1].score), &w[1].id));
        assert!(sorted, "{}: {items:?}", STEP_NAMES[i]);
    }
    assert!(history()[5].reconciled.review.items.len() > 1, "the split step queues several items");
}
