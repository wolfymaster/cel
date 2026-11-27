mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use canvas_app::{AppChange, Error};
use canvas_extract::{
    Decision, ElementKey, Extraction, GitRenames, IdMap, ReconcileConfig, Reconciled, Registry, RenameSource,
    ReviewKind, read_snapshot, reconcile,
};
use common::*;

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).expect("utf8").trim().to_owned()
}

/// Unchanged across the commits, so git still sees the moved file as a rename.
const STEADY: &str = "export function clamp(value: number, low: number, high: number): number {\n  \
                      if (value < low) {\n    return low;\n  }\n  if (value > high) {\n    return high;\n  }\n  \
                      return value;\n}\n\nexport function describe(label: string, amount: number): string {\n  \
                      return label + ': ' + amount.toFixed(2);\n}\n\n";

const BODY: &str = "{\n  const amount = items.reduce((acc, item) => acc + item.price * item.quantity, 0);\n  \
                    return amount > limit ? limit : amount;\n}\n";

fn extract(repo: &Path) -> Extraction {
    let registry = Registry::standard();
    let snapshot = read_snapshot(repo, &registry.specs()).expect("snapshot").snapshot;
    registry.extract(&snapshot).expect("extract").extraction
}

/// Reconciles two commits where `src/cart.ts#total` becomes `src/basket.ts#sum`: the file moves
/// and the function is renamed, so the symbol's id is carried on body evidence alone.
fn rename_reconciliation(app: &TestApp) -> Reconciled {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    git(repo, &["init", "-q", "-b", "main"]);
    fs::create_dir_all(repo.join("src")).expect("mkdir");
    let signature = "(items: {price: number; quantity: number}[], limit: number): number";
    fs::write(repo.join("src/cart.ts"), format!("{STEADY}export function total{signature} {BODY}")).expect("write");
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "one"]);
    let first_sha = git(repo, &["rev-parse", "HEAD"]);
    let first = extract(repo);

    let mut ids = canvas_extract::CounterIds::starting_at(1);
    let initial = reconcile(&Extraction::default(), &IdMap::new(), &first, &[], &ReconcileConfig::default(), &mut ids)
        .expect("first reconcile");
    app.record_reconcile(initial.clone()).expect("record first");
    assert!(app.review_items().is_empty());

    git(repo, &["mv", "src/cart.ts", "src/basket.ts"]);
    fs::write(repo.join("src/basket.ts"), format!("{STEADY}export function sum{signature} {BODY}")).expect("write");
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "two"]);
    let second_sha = git(repo, &["rev-parse", "HEAD"]);
    let second = extract(repo);

    let renames = GitRenames::new(repo).renames(&first_sha, &second_sha).expect("renames");
    reconcile(&first, &initial.ids, &second, &renames, &ReconcileConfig::default(), &mut ids).expect("reconcile")
}

fn rename_item(app: &TestApp) -> canvas_extract::ReviewItem {
    app.review_items().into_iter().find(|i| i.kind == ReviewKind::ProbableRename).expect("a probable rename")
}

#[test]
fn test_review_end_to_end_accept_keeps_the_carried_id() {
    let h = harness();
    let reconciled = rename_reconciliation(&h.app);
    let carried = reconciled.ids.get(&ElementKey::symbol("src/basket.ts", "sum")).cloned().expect("carried id");

    let mut rx = h.app.subscribe();
    h.app.record_reconcile(reconciled).expect("record");
    assert_eq!(rx.try_recv().expect("event").change, AppChange::ReviewChanged);

    let item = rename_item(&h.app);
    assert_eq!(item.to, ElementKey::symbol("src/basket.ts", "sum"));
    assert_eq!(item.candidates[0].id, carried);

    let decided = h.app.decide_review(&item.id, Decision::Accept { candidate: 0 }).expect("accept");
    assert_eq!(decided.decision, Some(Decision::Accept { candidate: 0 }));
    assert_eq!(h.app.id_map().get(&item.to), Some(&carried));
    assert_eq!(rx.try_recv().expect("event").change, AppChange::ReviewChanged);
    assert_eq!(h.app.review_items().last().map(|i| i.id.as_str()), Some(item.id.as_str()), "decided items sort last");
}

#[test]
fn test_review_reject_mints_an_id_from_the_apps_generator() {
    let h = harness();
    let reconciled = rename_reconciliation(&h.app);
    h.app.record_reconcile(reconciled).expect("record");
    let item = rename_item(&h.app);
    let carried = item.candidates[0].id.clone();

    h.app.decide_review(&item.id, Decision::Reject).expect("reject");
    let fresh = h.app.id_map().get(&item.to).cloned().expect("mapped");
    assert_ne!(fresh, carried);
    assert!(fresh < h.app.next_id().expect("next"), "the fresh id came from the same increasing generator");
}

#[test]
fn test_review_decision_failures_change_nothing_and_emit_nothing() {
    let h = harness();
    let reconciled = rename_reconciliation(&h.app);
    h.app.record_reconcile(reconciled).expect("record");
    let item = rename_item(&h.app);
    let (ids_before, items_before) = (h.app.id_map(), h.app.review_items());

    let mut rx = h.app.subscribe();
    let err = h.app.decide_review("no-such-item", Decision::Reject).expect_err("unknown");
    assert!(matches!(err, Error::Extract(canvas_extract::Error::UnknownReviewItem(_))), "{err:?}");
    let err = h.app.decide_review(&item.id, Decision::Accept { candidate: 9 }).expect_err("bad candidate");
    assert!(matches!(err, Error::Extract(canvas_extract::Error::BadCandidate { .. })), "{err:?}");
    assert_eq!((h.app.id_map(), h.app.review_items()), (ids_before, items_before));
    assert!(rx.try_recv().is_err());

    h.app.decide_review(&item.id, Decision::Accept { candidate: 0 }).expect("accept");
    let err = h.app.decide_review(&item.id, Decision::Reject).expect_err("double decision");
    assert!(matches!(err, Error::Extract(canvas_extract::Error::AlreadyDecided(_))), "{err:?}");
}

#[test]
fn test_record_reconcile_twice_keeps_decisions() {
    let h = harness();
    let reconciled = rename_reconciliation(&h.app);
    h.app.record_reconcile(reconciled.clone()).expect("record");
    let item = rename_item(&h.app);
    h.app.decide_review(&item.id, Decision::Accept { candidate: 0 }).expect("accept");

    h.app.record_reconcile(reconciled).expect("record again");
    let again = rename_item(&h.app);
    assert_eq!(again.decision, Some(Decision::Accept { candidate: 0 }), "decision survives re-reconciling");
    assert_eq!(h.app.review_items().len(), 1, "no duplicate item");
}

#[test]
fn test_record_reconcile_rejects_duplicate_ids_and_keeps_state() {
    let h = harness();
    let mut reconciled = rename_reconciliation(&h.app);
    let before = h.app.id_map();
    let held = reconciled.ids.iter().next().map(|(_, id)| id.clone()).expect("an id");
    reconciled.ids.insert(ElementKey::module("src/other.ts"), held);
    let err = h.app.record_reconcile(reconciled).expect_err("duplicate id");
    assert!(matches!(err, Error::Extract(canvas_extract::Error::DuplicateId { .. })), "{err:?}");
    assert_eq!(h.app.id_map(), before);
    assert!(h.app.review_items().is_empty());
}

#[test]
fn test_record_reconcile_review_collision_keeps_state() {
    let h = harness();
    let reconciled = rename_reconciliation(&h.app);
    h.app.record_reconcile(reconciled.clone()).expect("record");
    let (ids_before, items_before) = (h.app.id_map(), h.app.review_items());

    let mut clash = reconciled;
    clash.review.items[0].to = ElementKey::symbol("src/elsewhere.ts", "x");
    let err = h.app.record_reconcile(clash).expect_err("collision");
    assert!(matches!(err, Error::Extract(canvas_extract::Error::ReviewIdCollision(_))), "{err:?}");
    assert_eq!((h.app.id_map(), h.app.review_items()), (ids_before, items_before));
}
