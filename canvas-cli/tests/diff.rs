mod common;

use common::Fixture;

fn two_branches() -> Fixture {
    let repo = Fixture::new();
    repo.write("a.txt", "x");
    repo.commit("code");
    repo.init_canvas();
    repo.node("keep", "module", None, &[]).node("change", "module", None, &[]).node("drop", "module", None, &[]);
    repo.commit("base model");
    repo.git(&["switch", "-q", "-c", "feat"]);
    std::fs::remove_file(repo.path().join(".canvas/nodes/drop.json")).unwrap();
    repo.node("change", "module", None, &[("a.txt", "")]).node("fresh", "service", None, &[]);
    repo.commit("feature model");
    repo
}

#[test]
fn test_diff_one_ref_compares_with_the_default_branch() {
    let repo = two_branches();
    let run = repo.canvas(&["diff", "feat", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let got = run.json();
    assert_eq!(got["base"], "main");
    assert_eq!(got["head"], "feat");
    assert_eq!(got["added"], serde_json::json!(["node:fresh"]));
    assert_eq!(got["modified"], serde_json::json!(["node:change"]));
    assert_eq!(got["removed"], serde_json::json!(["node:drop"]));
}

#[test]
fn test_diff_two_refs_are_base_then_head() {
    let repo = two_branches();
    let run = repo.canvas(&["diff", "feat", "main", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let got = run.json();
    assert_eq!(got["added"], serde_json::json!(["node:drop"]));
    assert_eq!(got["removed"], serde_json::json!(["node:fresh"]));
}

#[test]
fn test_diff_text_lists_counts_and_refs() {
    let repo = two_branches();
    let run = repo.canvas(&["diff", "feat"]);
    assert_eq!(
        run.stdout,
        "1 added, 1 modified, 1 removed (main..feat)\nadded:\n  node:fresh\nmodified:\n  node:change\nremoved:\n  node:drop\n"
    );
}

#[test]
fn test_diff_against_a_base_without_a_model_counts_everything_as_added() {
    let repo = Fixture::new();
    repo.write("a.txt", "x");
    repo.commit("code");
    repo.git(&["switch", "-q", "-c", "feat"]);
    repo.init_canvas();
    repo.node("n1", "module", None, &[]);
    repo.commit("model");
    let run = repo.canvas(&["diff", "feat", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(run.json()["added"], serde_json::json!(["node:n1"]));
    assert!(run.stderr.contains("empty model"), "{}", run.stderr);
}

#[test]
fn test_diff_head_without_a_model_is_a_usage_error() {
    let repo = two_branches();
    repo.git(&["switch", "-q", "main"]);
    repo.git(&["switch", "-q", "-c", "bare"]);
    repo.git(&["rm", "-r", "-q", ".canvas"]);
    repo.git(&["commit", "-q", "-m", "drop model"]);
    assert_eq!(repo.canvas(&["diff", "bare"]).code, 2);
}

#[test]
fn test_diff_format_parser_table() {
    use canvas_cli::diff::DiffFormat;
    let cases = [
        ("text", Some(DiffFormat::Text)),
        ("json", Some(DiffFormat::Json)),
        ("markdown", Some(DiffFormat::Markdown)),
        ("Markdown", None),
        ("md", None),
        ("", None),
    ];
    for (raw, want) in cases {
        assert_eq!(raw.parse::<DiffFormat>().ok(), want, "{raw:?}");
    }
}

#[test]
fn test_diff_format_flag_selects_the_output_and_json_still_works() {
    let repo = two_branches();
    let by_flag = repo.canvas(&["diff", "feat", "--format", "json"]);
    assert_eq!(by_flag.stdout, repo.canvas(&["diff", "feat", "--json"]).stdout);
    assert_eq!(repo.canvas(&["diff", "feat", "--format", "text"]).stdout, repo.canvas(&["diff", "feat"]).stdout);
    assert_eq!(repo.canvas(&["diff", "feat", "--format", "yaml"]).code, 2);
    assert_eq!(repo.canvas(&["diff", "feat", "--json", "--format", "text"]).code, 2);
}

#[test]
fn test_diff_markdown_lists_changes_without_violations() {
    let repo = two_branches();
    let run = repo.canvas(&["diff", "feat", "--format", "markdown"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "## Canvas diff: main..feat\n\n1 added, 1 modified, 1 removed, 0 new rule violations.\n\n\
         ### Added (1)\n\n- node:fresh\n\n### Modified (1)\n\n- node:change\n\n### Removed (1)\n\n- node:drop\n\n"
    );
}

/// A `must` and a `should` rule whose messages carry markdown-sensitive text, both broken by the
/// feature branch.
fn branch_with_nasty_rule_messages() -> Fixture {
    let repo = Fixture::new();
    repo.write("a.txt", "x");
    repo.commit("code");
    repo.init_canvas();
    repo.node("s1", "service", None, &[]).node("s2", "service", None, &[]);
    for (name, severity, spec, message) in [
        (
            "a-should",
            "should",
            serde_json::json!({"kind": "service-has-area"}),
            "area `missing` | <b>bold</b> & more\nsecond line @octocat #12 see https://example.com/a and WWW.example.com",
        ),
        (
            "z-must",
            "must",
            serde_json::json!({"kind": "edge-filter", "when": [{"edge_kind": "calls", "cross_service": true}]}),
            "no *direct* calls_[x](y)",
        ),
    ] {
        let rule = serde_json::json!({
            "format": 1, "name": name, "engine": "predicate", "severity": severity, "message": message, "spec": spec
        });
        repo.write(
            &format!(".canvas/rules/{name}.json"),
            &format!("{}\n", serde_json::to_string_pretty(&rule).unwrap()),
        );
    }
    for (service, prefix) in [("s1", "m"), ("s2", "n")] {
        repo.node(&format!("{prefix}1"), "module", Some(service), &[]);
    }
    repo.commit("base with rules");
    repo.git(&["switch", "-q", "-c", "feat"]);
    let edge = serde_json::json!({"id": "e1", "from": "m1", "to": "n1", "kind": "calls", "label": ""});
    repo.write(".canvas/edges/e1.json", &format!("{edge}\n"));
    repo.node("s3", "service", None, &[]);
    repo.commit("add call and a service");
    repo
}

#[test]
fn test_diff_markdown_golden_puts_must_violations_first_and_escapes_messages() {
    let repo = branch_with_nasty_rule_messages();
    let run = repo.canvas(&["diff", "main", "feat", "--format", "markdown"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let path = common::golden("diff_markdown.md");
    if std::env::var_os("CANVAS_UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &run.stdout).unwrap();
    }
    assert_eq!(run.stdout, std::fs::read_to_string(&path).unwrap());
    let rows: Vec<&str> = run.stdout.lines().filter(|l| l.starts_with("| ")).collect();
    for row in &rows {
        assert_eq!(row.matches(" | ").count(), 4, "unescaped pipe or split row: {row}");
        assert!(!row.contains("<b>"), "{row}");
    }
}
