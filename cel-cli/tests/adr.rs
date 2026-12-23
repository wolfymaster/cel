mod common;

use common::{Fixture, Run};
use serde_json::json;

const RULE: &str = "no-direct-calls";

/// Two services that call each other directly, and a rule against it.
fn repo() -> Fixture {
    let repo = Fixture::new();
    repo.write("a.txt", "x");
    repo.commit("code");
    repo.init_cel();
    repo.node("s1", "service", None, &[]).node("s2", "service", None, &[]);
    let edge = json!({"id": "e1", "from": "s1", "to": "s2", "kind": "calls", "label": ""});
    repo.write(".cel/edges/e1.json", &format!("{edge}\n"));
    let rule = json!({
        "format": 1, "name": RULE, "engine": "predicate", "severity": "should", "message": "use the bus",
        "spec": {"kind": "edge-filter", "when": [{"edge_kind": "calls"}]}
    });
    repo.write(&format!(".cel/rules/{RULE}.json"), &format!("{rule}\n"));
    repo.commit("cel");
    repo
}

fn add(repo: &Fixture, title: &str, extra: &[&str]) -> Run {
    let mut args = vec!["adr", "add", title, "--decision", "Do it.", "--reasoning", "It is simpler."];
    args.extend(extra);
    repo.cel(&args)
}

#[test]
fn test_adr_add_records_a_decision_whose_violations_name_it() {
    let repo = repo();
    let added = add(&repo, "Use the bus", &["--rule", RULE, "--governs", "s1,s2"]);
    assert_eq!((added.code, added.stdout.as_str()), (0, "recorded adr-use-the-bus\n"), "{}", added.stderr);

    let check = repo.cel(&["check", "--rules"]);
    assert_eq!(check.code, 1, "{}", check.stdout);
    assert!(check.stdout.contains("(adr adr-use-the-bus): use the bus"), "{}", check.stdout);
    assert!(check.stdout.contains("must[no-direct-calls]"), "the record's severity wins: {}", check.stdout);
    assert!(!check.stdout.contains("adr-incomplete"), "{}", check.stdout);
}

#[test]
fn test_adr_superseding_keeps_the_history_and_retires_the_rule() {
    let repo = repo();
    assert_eq!(add(&repo, "Use the bus", &["--rule", RULE]).code, 0);
    let new = add(&repo, "Call directly", &["--supersedes", "adr-use-the-bus"]);
    assert_eq!(new.code, 0, "{}", new.stderr);

    let list = repo.cel(&["adr", "list"]).stdout;
    assert!(list.contains("adr-call-directly") && !list.contains("adr-use-the-bus"), "{list}");
    assert!(repo.cel(&["adr", "list", "--all"]).stdout.contains("adr-use-the-bus  superseded"));

    let old = repo.cel(&["adr", "show", "adr-use-the-bus"]).stdout;
    assert!(old.contains("superseded: follow adr-call-directly"), "{old}");
    let shown = repo.cel(&["adr", "show", "adr-call-directly", "--format", "json"]).json();
    assert_eq!(shown["history"][0]["id"], "adr-use-the-bus");

    let check = repo.cel(&["check", "--rules"]);
    assert_eq!(check.code, 0, "{}", check.stdout);
}

#[test]
fn test_adr_list_for_a_node_leaves_out_records_about_others() {
    let repo = repo();
    add(&repo, "About one", &["--governs", "s1"]);
    add(&repo, "About all", &[]);
    let list = repo.cel(&["adr", "list", "--node", "s2"]).stdout;
    assert!(list.contains("adr-about-all") && !list.contains("adr-about-one"), "{list}");
}

#[test]
fn test_adr_refusals_exit_two_and_write_nothing() {
    let repo = repo();
    assert_eq!(add(&repo, "Use the bus", &[]).code, 0);
    let cases: [(&str, Run); 5] = [
        ("title in use", add(&repo, "Use the bus", &[])),
        ("unknown governed node", add(&repo, "Other", &["--governs", "ghost"])),
        ("superseding a non-record", add(&repo, "Other", &["--supersedes", "s1"])),
        ("unknown record", repo.cel(&["adr", "show", "adr-ghost"])),
        ("unknown node", repo.cel(&["adr", "list", "--node", "ghost"])),
    ];
    for (name, run) in cases {
        assert_eq!(run.code, 2, "{name}: {}", run.stderr);
    }
    assert_eq!(repo.cel(&["adr", "list", "--all"]).stdout.lines().count(), 1);
}
