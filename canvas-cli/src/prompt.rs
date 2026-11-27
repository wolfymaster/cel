//! Prompt templates: versioned Markdown files with `{{name}}` placeholders, filled by plain
//! substitution.

use std::collections::BTreeMap;

use canvas_core::{Manifest, Model, format_schemas};

use crate::error::Error;

/// The curation prompt, version 1.
pub const CURATE_TEMPLATE: &str = include_str!("../templates/curate.v1.md");
/// The invariants import prompt, version 1.
pub const INVARIANTS_TEMPLATE: &str = include_str!("../templates/invariants.v1.md");

const OPEN: &str = "{{";
const CLOSE: &str = "}}";

/// Fills every `{{name}}` of `template` from `values`. Substitution is one pass over the template,
/// so a value that itself contains `{{x}}` is left alone. Fails with `Template` for a placeholder
/// without a value and for a value nothing asked for, so a renamed placeholder cannot go unnoticed.
pub fn render(template: &str, values: &BTreeMap<&str, String>) -> Result<String, Error> {
    let mut out = String::with_capacity(template.len());
    let mut used = std::collections::BTreeSet::new();
    let mut rest = template;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let after = &rest[start + OPEN.len()..];
        let end = after.find(CLOSE).ok_or_else(|| Error::Template("unterminated placeholder".into()))?;
        let name = &after[..end];
        let value = values.get(name).ok_or_else(|| Error::Template(format!("no value for placeholder {name:?}")))?;
        out.push_str(value);
        used.insert(name);
        rest = &after[end + CLOSE.len()..];
    }
    out.push_str(rest);
    if let Some(unused) = values.keys().find(|k| !used.contains(*k)) {
        return Err(Error::Template(format!("value {unused:?} has no placeholder")));
    }
    Ok(out)
}

/// The ops JSON schema, pretty printed.
pub fn ops_schema() -> Result<String, Error> {
    let mut schemas = format_schemas();
    let ops = schemas.remove("ops").ok_or_else(|| Error::Template("canvas-core has no ops schema".into()))?;
    Ok(serde_json::to_string_pretty(&ops)?)
}

pub fn vocabulary_json(manifest: &Manifest) -> Result<String, Error> {
    Ok(serde_json::to_string_pretty(&serde_json::to_value(manifest.vocabulary())?)?)
}

pub fn conventions_json(manifest: &Manifest) -> Result<String, Error> {
    Ok(serde_json::to_string_pretty(&serde_json::to_value(manifest.conventions())?)?)
}

/// Most rejection errors shown on stderr after one attempt.
pub const MAX_SHOWN_ERRORS: usize = 10;
/// Most error lines a retry prompt carries.
pub const MAX_PROMPT_ERRORS: usize = 25;
/// Most characters of the rejected answer a retry prompt quotes back.
pub const MAX_PREVIOUS_ANSWER_CHARS: usize = 4000;

/// A rejected attempt, as the next prompt reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Retry {
    pub errors: Vec<String>,
    pub answer: String,
}

/// At most `cap` of `errors`, then one line saying how many more there were.
pub fn capped_lines(errors: &[String], cap: usize) -> Vec<String> {
    let mut lines: Vec<String> = errors.iter().take(cap).cloned().collect();
    let more = errors.len().saturating_sub(cap);
    if more > 0 {
        lines.push(format!("and {more} more error{}", if more == 1 { "" } else { "s" }));
    }
    lines
}

fn truncated_answer(answer: &str) -> String {
    let kept: String = answer.chars().take(MAX_PREVIOUS_ANSWER_CHARS).collect();
    let dropped = answer.chars().count().saturating_sub(MAX_PREVIOUS_ANSWER_CHARS);
    if dropped == 0 {
        kept
    } else {
        format!("{kept}\n... ({dropped} more character{} not shown)", if dropped == 1 { "" } else { "s" })
    }
}

/// What a retry prompt adds: the errors of the previous attempt (capped) and the answer they
/// are about (truncated), or nothing at the first attempt.
pub fn retry_section(retry: Option<&Retry>) -> String {
    let Some(retry) = retry else {
        return String::new();
    };
    let mut text = String::from(
        "\n## Errors from your previous attempt\n\nYour previous answer was rejected and nothing was \
         written. Fix every error below and reply again with the complete array of ops.\n\n",
    );
    for line in capped_lines(&retry.errors, MAX_PROMPT_ERRORS) {
        text.push_str(&format!("- {line}\n"));
    }
    text.push_str(&format!("\n### Your previous answer\n\n````\n{}\n````\n", truncated_answer(&retry.answer)));
    text
}

/// One line per node: id, kind and name, for prompts that must refer to existing nodes.
pub fn node_listing(model: &Model) -> String {
    if model.nodes.is_empty() {
        return "(the model has no nodes yet)".to_string();
    }
    model
        .nodes
        .values()
        .map(|n| format!("- `{}` ({}): {}", n.id, n.kind.as_str(), n.name))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(pairs: &[(&'static str, &str)]) -> BTreeMap<&'static str, String> {
        pairs.iter().map(|(k, v)| (*k, v.to_string())).collect()
    }

    #[test]
    fn test_render_table() {
        type Given = &'static [(&'static str, &'static str)];
        let cases: [(&str, &str, Given, Result<&str, &str>); 6] = [
            ("plain", "a {{x}} b {{y}}", &[("x", "1"), ("y", "2")], Ok("a 1 b 2")),
            ("repeat", "{{x}}{{x}}", &[("x", "ab")], Ok("abab")),
            ("value with braces is not re-expanded", "{{x}}", &[("x", "{{y}}"), ("y", "no")], Err("no placeholder")),
            ("missing value", "{{x}}", &[], Err("no value")),
            ("unused value", "text", &[("x", "1")], Err("no placeholder")),
            ("unterminated", "a {{x", &[("x", "1")], Err("unterminated")),
        ];
        for (name, template, given, want) in cases {
            match (render(template, &values(given)), want) {
                (Ok(got), Ok(want)) => assert_eq!(got, want, "{name}"),
                (Err(Error::Template(got)), Err(needle)) => assert!(got.contains(needle), "{name}: {got}"),
                (got, want) => panic!("{name}: {got:?} vs {want:?}"),
            }
        }
    }

    #[test]
    fn test_templates_only_use_known_placeholders() {
        for (template, names) in [
            (
                CURATE_TEMPLATE,
                &[
                    "mode",
                    "id_prefix",
                    "area_rule",
                    "ops_schema",
                    "vocabulary",
                    "conventions",
                    "guide",
                    "unit",
                    "existing",
                    "retry",
                ][..],
            ),
            (
                INVARIANTS_TEMPLATE,
                &["source_file", "id_prefix", "ops_schema", "vocabulary", "existing", "source_text", "retry"][..],
            ),
        ] {
            let all: BTreeMap<&str, String> = names.iter().map(|n| (*n, String::new())).collect();
            assert!(render(template, &all).is_ok());
        }
    }

    #[test]
    fn test_capped_lines_table() {
        let errors: Vec<String> = (1..=4).map(|i| format!("e{i}")).collect();
        for (cap, want) in [
            (4, vec!["e1", "e2", "e3", "e4"]),
            (5, vec!["e1", "e2", "e3", "e4"]),
            (3, vec!["e1", "e2", "e3", "and 1 more error"]),
            (1, vec!["e1", "and 3 more errors"]),
            (0, vec!["and 4 more errors"]),
        ] {
            assert_eq!(capped_lines(&errors, cap), want, "cap {cap}");
        }
    }

    #[test]
    fn test_retry_section_lists_errors_and_the_previous_answer() {
        assert_eq!(retry_section(None), "");
        let retry = Retry { errors: vec!["first".into(), "second".into()], answer: "[bad]".into() };
        let text = retry_section(Some(&retry));
        assert!(text.contains("- first\n- second\n"));
        assert!(text.contains("````\n[bad]\n````"));
        let long = Retry {
            errors: (0..30).map(|i| format!("e{i}")).collect(),
            answer: "x".repeat(MAX_PREVIOUS_ANSWER_CHARS + 5),
        };
        let text = retry_section(Some(&long));
        assert!(text.contains("- and 5 more errors\n"), "{text}");
        assert!(text.contains("(5 more characters not shown)"), "{text}");
        assert!(!text.contains("- e25\n"));
    }
}
