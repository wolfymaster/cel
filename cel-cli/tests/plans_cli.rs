mod common;

use common::Fixture;
use serde_json::json;

/// A repository with no commits and no .cel/: plans need neither.
fn repo() -> Fixture {
    Fixture::new()
}

/// Gives `plan` a task `id` between start and complete, by editing the plan file the way the
/// app would write it.
fn add_task(repo: &Fixture, plan: &str, id: &str) {
    let path = repo.path().join(format!(".git/cel/plans/{plan}.json"));
    let mut doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    doc["nodes"].as_array_mut().unwrap().insert(
        1,
        json!({"id": id, "kind": "task", "title": format!("Task {id}"), "status": "proposed", "notes": "", "refs": []}),
    );
    doc["edges"] = json!([{"from": "start", "to": id}, {"from": id, "to": "complete"}]);
    std::fs::write(&path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
}

fn create(repo: &Fixture, name: &str) {
    let run = repo.cel(&["plans", "create", name, "--title", &format!("Plan {name}")]);
    assert_eq!(run.code, 0, "{}", run.stderr);
}

#[test]
fn test_plans_create_list_show_and_tree() {
    let repo = repo();
    create(&repo, "root");
    add_task(&repo, "root", "a");
    let run = repo.cel(&["plans", "create", "kid", "--title", "Kid", "--parent", "root", "--node", "a"]);
    assert_eq!((run.code, run.stdout.as_str()), (0, "created kid under root task a\n"), "{}", run.stderr);
    create(&repo, "solo");

    let list = repo.cel(&["plans", "list"]);
    assert_eq!(list.code, 0, "{}", list.stderr);
    assert_eq!(list.stdout, "root  0/1  Plan root\n  a -> kid  0/0  Kid\nsolo  0/0  Plan solo\n");

    let list = repo.cel(&["plans", "list", "--format", "json"]).json();
    assert_eq!(list["plans"][0]["children"][0]["node"], "a");
    assert_eq!(list["plans"][0]["children"][0]["plan"]["name"], "kid");
    assert_eq!(list["plans"].as_array().unwrap().len(), 2, "a child plan is listed under its parent only");

    let tree = repo.cel(&["plans", "tree", "root"]);
    assert_eq!(tree.stdout, "root  0/1  Plan root\n  a -> kid  0/0  Kid\n");

    let show = repo.cel(&["plans", "show", "root"]);
    assert_eq!(show.code, 0, "{}", show.stderr);
    for want in ["progress: 0/1", "ready: a", "a  proposed  Task a", "child plan: kid  0/0"] {
        assert!(show.stdout.contains(want), "{want:?} in {}", show.stdout);
    }
    let show = repo.cel(&["plans", "show", "kid", "--format", "json"]).json();
    assert_eq!(show["parent"], json!({"plan": "root", "node": "a"}));
    let show = repo.cel(&["plans", "show", "root", "--format", "json"]).json();
    assert_eq!(show["children"][0]["name"], "kid");
    assert_eq!(show["ready"], json!(["a"]));
    assert!(repo.cel(&["plans", "show", "kid"]).stdout.contains("child plan of: root (task a)"));
}

#[test]
fn test_plans_link_and_unlink() {
    let repo = repo();
    create(&repo, "root");
    add_task(&repo, "root", "a");
    create(&repo, "kid");

    let run = repo.cel(&["plans", "link", "root", "a", "--plan", "kid"]);
    assert_eq!((run.code, run.stdout.as_str()), (0, "linked kid under root task a\n"), "{}", run.stderr);
    assert_eq!(repo.cel(&["plans", "tree", "root"]).stdout, "root  0/1  Plan root\n  a -> kid  0/0  Plan kid\n");

    let run = repo.cel(&["plans", "unlink", "root", "a"]);
    assert_eq!((run.code, run.stdout.as_str()), (0, "unlinked root task a\n"), "{}", run.stderr);
    assert_eq!(repo.cel(&["plans", "tree", "root"]).stdout, "root  0/1  Plan root\n");
}

#[test]
fn test_plans_refusals_exit_one_and_change_nothing() {
    let repo = repo();
    create(&repo, "root");
    add_task(&repo, "root", "a");
    create(&repo, "kid");
    create(&repo, "other");
    add_task(&repo, "other", "x");
    assert_eq!(repo.cel(&["plans", "link", "root", "a", "--plan", "kid"]).code, 0);
    let before = repo.cel(&["plans", "list", "--format", "json"]).stdout;

    let refused: &[(&str, &[&str], &str)] = &[
        ("name taken", &["create", "root", "--title", "T"], "already exists"),
        ("unknown plan", &["show", "ghost"], "unknown plan ghost"),
        ("link to a missing plan", &["link", "root", "a", "--plan", "ghost"], "unknown plan ghost"),
        ("second parent", &["link", "other", "x", "--plan", "kid"], "already the child plan of root"),
        ("self link", &["link", "other", "x", "--plan", "other"], "its own child plan"),
        ("link on start", &["link", "other", "start", "--plan", "root"], "cannot have a child plan"),
        ("unknown node", &["unlink", "other", "nope"], "unknown plan node nope"),
        ("node of another plan", &["unlink", "kid", "a"], "unknown plan node a"),
        ("bad node id", &["link", "other", "Bad_Id", "--plan", "root"], "invalid plan node id"),
        ("bad plan name", &["show", "../x"], "invalid plan name"),
        (
            "failed child creation",
            &["create", "late", "--title", "L", "--parent", "root", "--node", "start"],
            "cannot have a child plan",
        ),
    ];
    for (name, args, message) in refused {
        let mut full = vec!["plans"];
        full.extend_from_slice(args);
        let run = repo.cel(&full);
        assert_eq!(run.code, 1, "{name}: {}", run.stderr);
        assert!(run.stderr.contains(message), "{name}: {}", run.stderr);
    }
    assert_eq!(repo.cel(&["plans", "list", "--format", "json"]).stdout, before);
    assert_eq!(repo.cel(&["plans", "show", "late"]).code, 1, "a refused child creation leaves no plan behind");
}

#[test]
fn test_plans_cycle_is_refused() {
    let repo = repo();
    for name in ["top", "mid"] {
        create(&repo, name);
        add_task(&repo, name, "t");
    }
    assert_eq!(repo.cel(&["plans", "link", "top", "t", "--plan", "mid"]).code, 0);
    let run = repo.cel(&["plans", "link", "mid", "t", "--plan", "top"]);
    assert_eq!(run.code, 1);
    assert!(run.stderr.contains("loop back onto itself"), "{}", run.stderr);
}

#[test]
fn test_plans_unusable_input_exits_two() {
    let repo = repo();
    create(&repo, "root");
    std::fs::write(repo.path().join(".git/cel/plans/broken.json"), "{").unwrap();
    let run = repo.cel(&["plans", "list"]);
    assert_eq!(run.code, 2, "a plan file that cannot be read stops the command: {}", run.stderr);
    let run = repo.cel(&["plans", "create", "x"]);
    assert_eq!(run.code, 2, "a missing --title is a usage error: {}", run.stderr);
    let run = repo.cel(&["plans", "create", "x", "--title", "T", "--parent", "root"]);
    assert_eq!(run.code, 2, "--parent needs --node: {}", run.stderr);
}

/// Gives `plan` a decision `d` with options `a` and `b`, each leading to its own task, by editing
/// the plan file the way the app would write it.
fn add_fork(repo: &Fixture, plan: &str) {
    let path = repo.path().join(format!(".git/cel/plans/{plan}.json"));
    let mut doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let task = |id: &str| json!({"id": id, "kind": "task", "title": format!("Task {id}"), "status": "proposed", "notes": "", "refs": []});
    let nodes = doc["nodes"].as_array_mut().unwrap();
    nodes.insert(
        1,
        json!({"id": "d", "kind": "decision", "title": "Which way?", "status": "proposed", "notes": "", "refs": [],
               "options": [{"id": "a", "label": "Way A"}, {"id": "b", "label": "Way B"}]}),
    );
    nodes.insert(2, task("x"));
    nodes.insert(3, task("y"));
    doc["edges"] = json!([
        {"from": "start", "to": "d"},
        {"from": "d", "to": "x", "option": "a"},
        {"from": "d", "to": "y", "option": "b"},
        {"from": "x", "to": "complete"},
        {"from": "y", "to": "complete"},
    ]);
    std::fs::write(&path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
}

#[test]
fn test_plans_decide_skips_the_other_branch_and_show_marks_the_option_taken() {
    let repo = repo();
    create(&repo, "p");
    add_fork(&repo, "p");
    let show = repo.cel(&["plans", "show", "p"]);
    for want in ["d (decision)  proposed  Which way?", "option a: Way A", "d -> x  [a]", "ready: d"] {
        assert!(show.stdout.contains(want), "{want:?} in {}", show.stdout);
    }

    let run = repo.cel(&["plans", "decide", "p", "d", "b"]);
    assert_eq!((run.code, run.stdout.as_str()), (0, "decided d in p: b\n"), "{}", run.stderr);
    let show = repo.cel(&["plans", "show", "p"]);
    for want in ["progress: 0/1", "x  skipped  Task x", "option b: Way B  <- taken", "ready: y"] {
        assert!(show.stdout.contains(want), "{want:?} in {}", show.stdout);
    }
    let json = repo.cel(&["plans", "show", "p", "--format", "json"]).json();
    assert_eq!(json["plan"]["nodes"][1]["decision"], "b");
    assert_eq!(json["progress"], json!({"done": 0, "total": 1}));
}

#[test]
fn test_plans_decide_refusals_exit_one_and_change_nothing() {
    let repo = repo();
    create(&repo, "p");
    add_fork(&repo, "p");
    for args in [["plans", "decide", "p", "d", "nope"], ["plans", "decide", "p", "x", "a"]] {
        let run = repo.cel(&args);
        assert_eq!(run.code, 1, "{args:?}: {}", run.stderr);
    }
    assert_eq!(repo.cel(&["plans", "decide", "p", "d", "a"]).code, 0);
    assert_eq!(repo.cel(&["plans", "decide", "p", "d", "b"]).code, 1, "a decision is taken once");
    assert!(repo.cel(&["plans", "show", "p"]).stdout.contains("option a: Way A  <- taken"));
}

/// Leaves a message from the person in the plan's chat, the way the page's server writes it.
fn write_reply(repo: &Fixture, plan: &str, text: &str) {
    let path = repo.path().join(format!(".git/cel/plans/{plan}.json"));
    let mut doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    doc["messages"] = json!([{"id": 1, "author": "user", "text": text, "at": 1, "question": "which database?"}]);
    std::fs::write(&path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
}

#[test]
fn test_plans_wait_ends_with_the_reply_and_leaves_it_unread() {
    let repo = repo();
    create(&repo, "p");
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| repo.cel(&["plans", "wait", "p"]));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!waiting.is_finished(), "nothing was written yet");
        write_reply(&repo, "p", "postgres");
        let run = waiting.join().expect("wait");
        assert_eq!(run.code, 0, "{}", run.stderr);
        assert!(run.stdout.contains("p #1: postgres\n  answers: which database?\n"), "{}", run.stdout);
        assert!(run.stdout.contains(r#"confirm {"p":1}"#), "{}", run.stdout);
    });
    let again = repo.cel(&["plans", "wait", "--format", "json"]).json();
    assert_eq!(again["messages"][0]["text"], "postgres", "still unread, so a second wait ends at once");
}

#[test]
fn test_plans_are_the_same_from_every_worktree() {
    let repo = repo();
    repo.write("a.txt", "x");
    repo.commit("code");
    create(&repo, "p");
    let elsewhere = tempfile::tempdir().expect("dir");
    let linked = elsewhere.path().join("linked");
    repo.git(&["worktree", "add", "-q", linked.to_str().expect("utf-8"), "-b", "feat"]);
    assert_eq!(common::run_in(&linked, &["plans", "list"]).stdout, "p  0/0  Plan p\n");
}

#[test]
fn test_plans_wait_ends_without_open_plans_and_refuses_an_unknown_one() {
    let repo = repo();
    let run = repo.cel(&["plans", "wait"]);
    assert_eq!((run.code, run.stdout.as_str()), (0, "nothing to wait for: every plan is complete\n"));
    assert_eq!(repo.cel(&["plans", "wait", "nope"]).code, 1);
}
