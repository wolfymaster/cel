mod common;

use common::Fixture;
use serde_json::json;

fn cel_ok(repo: &Fixture, args: &[&str]) -> String {
    let run = repo.cel(args);
    assert_eq!(run.code, 0, "{args:?}: {}", run.stderr);
    run.stdout
}

/// Marks a plan complete the way the app would store it: `complete` done with nothing between.
fn finish(repo: &Fixture, plan: &str) {
    let path = repo.path().join(format!(".git/cel/plans/{plan}.json"));
    let mut doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for node in doc["nodes"].as_array_mut().unwrap() {
        if node["id"] == "complete" {
            node["status"] = json!("done");
        }
    }
    std::fs::write(&path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
}

#[test]
fn test_releases_collect_plans_and_ship_when_ready() {
    let repo = Fixture::new();
    assert_eq!(
        cel_ok(&repo, &["releases", "create", "launch", "--title", "Launch", "--description", "ship it"]),
        "created release launch\n"
    );
    assert_eq!(
        cel_ok(&repo, &["plans", "create", "api", "--title", "API", "--release", "launch"]),
        "created api in release launch\n"
    );
    cel_ok(&repo, &["plans", "create", "ui", "--title", "UI", "--release", "launch"]);
    cel_ok(&repo, &["releases", "need", "add", "launch", "ui", "api"]);

    assert_eq!(cel_ok(&repo, &["releases", "list"]), "launch  planned  0/0  Launch\n  api  0/0  API\n  ui  0/0  UI\n");
    let show = cel_ok(&repo, &["releases", "show", "launch"]);
    for want in ["ship it", "plans:", "order:", "ui after api"] {
        assert!(show.contains(want), "{want:?} in {show}");
    }
    let json = repo.cel(&["releases", "show", "launch", "--format", "json"]).json();
    assert_eq!(json["status"], "planned");
    assert_eq!(json["release"]["needs"], json!([{"plan": "ui", "needs": "api"}]));
    assert_eq!(json["plans"].as_array().unwrap().len(), 2);

    let run = repo.cel(&["releases", "ship", "launch"]);
    assert_eq!(run.code, 1);
    assert!(run.stderr.contains("not ready"), "{}", run.stderr);
    let run = repo.cel(&["releases", "delete", "launch"]);
    assert_eq!(run.code, 1);
    assert!(run.stderr.contains("still holds the plan"), "{}", run.stderr);

    finish(&repo, "api");
    finish(&repo, "ui");
    assert_eq!(repo.cel(&["releases", "show", "launch", "--format", "json"]).json()["status"], "ready");
    assert_eq!(cel_ok(&repo, &["releases", "ship", "launch"]), "shipped launch\n");
    let shipped = repo.cel(&["releases", "show", "launch", "--format", "json"]).json();
    assert_eq!(shipped["status"], "shipped");
    assert!(shipped["release"]["shipped_at"].is_number());
    assert_eq!(repo.cel(&["plans", "move", "api", "none"]).code, 1, "a shipped release keeps its plans");
}

#[test]
fn test_plans_move_between_releases_and_layers_and_needs_are_edited() {
    let repo = Fixture::new();
    cel_ok(&repo, &["releases", "create", "one", "--title", "One"]);
    cel_ok(&repo, &["releases", "create", "two", "--title", "Two"]);
    cel_ok(&repo, &["plans", "create", "p", "--title", "P"]);
    assert_eq!(cel_ok(&repo, &["plans", "move", "p", "one"]), "moved p into release one\n");
    assert_eq!(cel_ok(&repo, &["plans", "move", "p", "two"]), "moved p into release two\n");
    assert_eq!(repo.cel(&["releases", "show", "one", "--format", "json"]).json()["plans"], json!([]));
    assert_eq!(cel_ok(&repo, &["plans", "move", "p", "none"]), "p is in no release\n");
    assert_eq!(cel_ok(&repo, &["releases", "layer", "two", "feat/two"]), "two is modelled on layer feat/two\n");
    assert!(cel_ok(&repo, &["releases", "show", "two"]).contains("layer: feat/two"));
    assert_eq!(cel_ok(&repo, &["releases", "layer", "two", "none"]), "two has no layer\n");
    cel_ok(&repo, &["releases", "delete", "one"]);
    assert_eq!(repo.cel(&["releases", "show", "one"]).code, 1);
}

#[test]
fn test_release_refusals_exit_one_and_unusable_input_exits_two() {
    let repo = Fixture::new();
    cel_ok(&repo, &["releases", "create", "r", "--title", "R"]);
    cel_ok(&repo, &["plans", "create", "a", "--title", "A", "--release", "r"]);
    let refused: &[(&str, &[&str], &str)] = &[
        ("name taken", &["create", "r", "--title", "T"], "already exists"),
        ("unknown release", &["show", "ghost"], "unknown release ghost"),
        ("plan in no release", &["need", "add", "r", "a", "ghost"], "not one of its plans"),
        ("bad name", &["show", "../x"], "invalid plan name"),
    ];
    for (name, args, message) in refused {
        let mut full = vec!["releases"];
        full.extend_from_slice(args);
        let run = repo.cel(&full);
        assert_eq!(run.code, 1, "{name}: {}", run.stderr);
        assert!(run.stderr.contains(message), "{name}: {}", run.stderr);
    }
    let run = repo.cel(&["plans", "create", "x", "--title", "T", "--release", "ghost"]);
    assert_eq!(run.code, 1);
    assert!(run.stderr.contains("unknown release ghost"), "{}", run.stderr);
    assert_eq!(repo.cel(&["plans", "show", "x"]).code, 1, "a refused plan leaves nothing behind");
    let run = repo.cel(&["plans", "create", "x", "--title", "T", "--release", "r", "--parent", "a", "--node", "n"]);
    assert_eq!(run.code, 2, "--release and --parent together is a usage error: {}", run.stderr);
    let run = repo.cel(&["releases", "create", "y"]);
    assert_eq!(run.code, 2, "a missing --title is a usage error: {}", run.stderr);
}
