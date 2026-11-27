mod common;

use common::{Fixture, run_in};

#[test]
fn test_schema_prints_every_kind_as_one_object() {
    let repo = Fixture::new();
    let run = repo.canvas(&["schema"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let all = run.json();
    for kind in ["manifest", "node", "edge", "machine", "ops"] {
        assert!(all.get(kind).is_some(), "{kind}");
    }
}

#[test]
fn test_schema_kind_prints_one_schema_and_needs_no_repository() {
    let dir = tempfile::tempdir().unwrap();
    let all = run_in(dir.path(), &["schema"]).json();
    for kind in ["manifest", "node", "edge", "machine", "ops"] {
        let one = run_in(dir.path(), &["schema", "--kind", kind]);
        assert_eq!(one.code, 0, "{kind}");
        assert_eq!(one.json(), all[kind], "{kind}");
    }
}

#[test]
fn test_usage_errors_exit_two() {
    let repo = Fixture::new();
    for args in [&["nonsense"][..], &["schema", "--kind", "bogus"], &["diff"]] {
        assert_eq!(repo.canvas(args).code, 2, "{args:?}");
    }
}
