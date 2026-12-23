//! `cel diff`: what one revision's model adds, changes and removes against another's.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::str::FromStr;

use cel_core::{ChangeKind, Conventions, Layer, Model, RuleDef, RuleName, RuleSeverity, deserialize_cel, diff};
use cel_rules::{EngineRegistry, Violation, merge_checked};
use serde::Serialize;

use crate::check;
use crate::error::Error;
use crate::repo::Repo;
use crate::report::Reporter;
use crate::rules::{self, RuleSelection};

/// How `cel diff` prints its report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffFormat {
    Text,
    Json,
    /// A report for a pull request comment.
    Markdown,
}

impl FromStr for DiffFormat {
    type Err = Error;

    fn from_str(raw: &str) -> Result<Self, Error> {
        match raw {
            "text" => Ok(DiffFormat::Text),
            "json" => Ok(DiffFormat::Json),
            "markdown" => Ok(DiffFormat::Markdown),
            other => Err(Error::Usage(format!("unknown diff format {other:?}; expected text, json or markdown"))),
        }
    }
}

/// Characters that CommonMark gives meaning to inside running text or a table cell.
const MARKDOWN_SPECIAL: &str = "\\`*_[]|~@#";

/// `text` made safe to put in a markdown table cell or line: names come from repository files, so
/// they must not open tags, links or code spans, split a table row or start a new block. Line
/// breaks become spaces; `<`, `>` and `&` become entities; other markup characters are backslashed,
/// which also stops `@name` from mentioning someone. Bare links (`scheme://`, `www.`) are broken
/// with character references so a renderer does not turn them into live links.
fn escape_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' | '\r' => out.push(' '),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            c if MARKDOWN_SPECIAL.contains(c) => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    break_autolinks(&out)
}

/// Replaces the `:` of every `://` and the `.` of every `www.` (any case) with a character
/// reference. Lowercasing ASCII keeps byte offsets, so matches in `lower` index into `text`.
fn break_autolinks(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if lower[i..].starts_with("://") {
            out.push_str("&#58;");
            i += 1;
        } else if lower[i..].starts_with("www.") {
            out.push_str(&text[i..i + 3]);
            out.push_str("&#46;");
            i += 4;
        } else {
            let Some(c) = text[i..].chars().next() else {
                break;
            };
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

/// The elements one model changed against another, grouped. Every list is sorted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiffReport {
    pub base: String,
    pub head: String,
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub removed: Vec<String>,
    /// Rule violations the head model has and the base model does not.
    pub new_violations: Vec<Violation>,
}

// Writing to a String cannot fail, so the `write!` results in the renderers are dropped.
impl DiffReport {
    pub fn render_text(&self) -> String {
        let mut text = String::new();
        let _ = writeln!(
            text,
            "{} added, {} modified, {} removed ({}..{})",
            self.added.len(),
            self.modified.len(),
            self.removed.len(),
            self.base,
            self.head
        );
        for (label, refs) in [("added", &self.added), ("modified", &self.modified), ("removed", &self.removed)] {
            if refs.is_empty() {
                continue;
            }
            let _ = writeln!(text, "{label}:");
            for reference in refs {
                let _ = writeln!(text, "  {reference}");
            }
        }
        if !self.new_violations.is_empty() {
            text.push_str("new rule violations:\n");
            for violation in &self.new_violations {
                let _ = write!(text, "  {}", rules::render_violation(violation));
            }
        }
        text
    }

    /// A pull request comment: heading, summary, new rule violations (`must` first) and then one
    /// list per kind of change. Equal reports give equal text.
    pub fn render_markdown(&self) -> String {
        let mut text = format!("## cel diff: {}..{}\n\n", escape_markdown(&self.base), escape_markdown(&self.head));
        let _ = writeln!(
            text,
            "{} added, {} modified, {} removed, {} new rule violations.\n",
            self.added.len(),
            self.modified.len(),
            self.removed.len(),
            self.new_violations.len()
        );
        if !self.new_violations.is_empty() {
            let mut violations: Vec<&Violation> = self.new_violations.iter().collect();
            violations.sort_by_key(|v| v.severity != RuleSeverity::Must);
            text.push_str("### New rule violations\n\n| Severity | Rule | Elements | Invariant or decision | Message |\n| --- | --- | --- | --- | --- |\n");
            for v in violations {
                let refs: Vec<String> = v.element_refs.iter().map(|r| escape_markdown(&r.to_string())).collect();
                let invariant = v
                    .invariant_id
                    .as_ref()
                    .or(v.adr_id.as_ref())
                    .map(|id| escape_markdown(&id.to_string()))
                    .unwrap_or_default();
                let _ = writeln!(
                    text,
                    "| {} | {} | {} | {} | {} |",
                    v.severity,
                    escape_markdown(&v.rule.to_string()),
                    refs.join(", "),
                    invariant,
                    escape_markdown(&v.message)
                );
            }
            text.push('\n');
        }
        for (label, refs) in [("Added", &self.added), ("Modified", &self.modified), ("Removed", &self.removed)] {
            if refs.is_empty() {
                continue;
            }
            let _ = writeln!(text, "### {label} ({})\n", refs.len());
            for reference in refs {
                let _ = writeln!(text, "- {}", escape_markdown(reference));
            }
            text.push('\n');
        }
        if self.added.is_empty() && self.modified.is_empty() && self.removed.is_empty() {
            text.push_str("The model is unchanged.\n");
        }
        text
    }
}

struct Loaded {
    model: Model,
    rules: BTreeMap<RuleName, RuleDef>,
    conventions: Conventions,
    default_branch: Option<String>,
}

/// Loads `.cel/` as committed at `rev`; `None` when that revision has none.
fn load_at(repo: &Repo, rev: &str) -> Result<Option<Loaded>, Error> {
    let Some(files) = repo.cel_at(rev)? else {
        return Ok(None);
    };
    let cel = deserialize_cel(&files)?.cel;
    let default_branch = cel.manifest.as_ref().and_then(|m| m.project().default_branch.clone());
    let conventions = cel.manifest.map(|m| m.conventions().clone()).unwrap_or_default();
    Ok(Some(Loaded { model: cel.model, rules: cel.rules, conventions, default_branch }))
}

/// Sorts the layer's changes into the report's three lists, and finds the violations they add to
/// `base_model` under the rules of `rules_from`. The head's rules judge both models: a violation
/// is new when they find it after the change and not before. Rules that exist only in the base are
/// not run, since the branch dropped them on purpose, and a base without rules would otherwise
/// hide every new one.
fn report(
    base: String,
    head: String,
    base_model: &Model,
    rules_from: &Loaded,
    layer: Layer,
) -> Result<DiffReport, Error> {
    let (mut added, mut modified, mut removed) = (Vec::new(), Vec::new(), Vec::new());
    for (reference, change) in &layer.changes {
        match change.kind {
            ChangeKind::Added => added.push(reference.to_string()),
            ChangeKind::Modified => modified.push(reference.to_string()),
            ChangeKind::Removed => removed.push(reference.to_string()),
        }
    }
    let registry = EngineRegistry::with_defaults()?;
    let rule_set = rules::rule_set(&rules_from.rules, &rules_from.conventions, &registry, &RuleSelection::All)?;
    let new_violations = merge_checked(base_model, &[layer], &rule_set)?.new_violations;
    Ok(DiffReport { base, head, added, modified, removed, new_violations })
}

/// Compares the model at `head` with the one at `base`; with no `base`, the default branch is
/// the base. A revision without `.cel/` counts as an empty model for the base (a branch that
/// introduces the model adds everything) and is an error for the head.
pub fn diff_revisions(repo: &Repo, base: Option<&str>, head: &str, reporter: &Reporter) -> Result<DiffReport, Error> {
    let head_loaded = load_at(repo, head)?.ok_or_else(|| Error::NoCel(format!("revision {head}")))?;
    let base_name = match base {
        Some(name) => name.to_string(),
        None => repo.cel_repo().default_branch(head_loaded.default_branch.as_deref(), None)?,
    };
    let base_model = match load_at(repo, &base_name)? {
        Some(loaded) => loaded.model,
        None => {
            reporter.warn(&format!("{base_name} has no .cel directory; comparing against an empty model"));
            Model::new()
        }
    };
    let changes = diff(&base_model, &head_loaded.model);
    report(base_name, head.to_string(), &base_model, &head_loaded, Layer { name: head.to_string(), changes })
}

/// Compares the model at `base` (default: the default branch) with that model after the stored
/// layer `layer` is merged over it; the layer's own changes are the diff. The base's rules judge
/// the result, since a layer carries no rules of its own.
pub fn diff_layer(repo: &Repo, base: Option<&str>, layer: &str) -> Result<DiffReport, Error> {
    let overlay = check::load_layers(repo, &[layer.to_string()])?.remove(0);
    let base_rev = match base {
        Some(rev) => rev.to_string(),
        None => repo.cel_repo().default_branch(None, None)?,
    };
    let loaded = load_at(repo, &base_rev)?.ok_or_else(|| Error::NoCel(format!("revision {base_rev}")))?;
    let base_model = loaded.model.clone();
    report(base_rev, format!("layer:{layer}"), &base_model, &loaded, overlay)
}
