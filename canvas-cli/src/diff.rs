//! `canvas diff`: what one revision's model adds, changes and removes against another's.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::str::FromStr;

use canvas_core::{ChangeKind, Conventions, Layer, Model, RuleDef, RuleName, RuleSeverity, deserialize_canvas, diff};
use canvas_rules::{EngineRegistry, Violation, merge_checked};
use serde::Serialize;

use crate::error::Error;
use crate::repo::Repo;
use crate::report::Reporter;
use crate::rules::{self, RuleSelection};

/// How `canvas diff` prints its report.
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
        let mut text = format!("## Canvas diff: {}..{}\n\n", escape_markdown(&self.base), escape_markdown(&self.head));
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
            text.push_str("### New rule violations\n\n| Severity | Rule | Elements | Invariant | Message |\n| --- | --- | --- | --- | --- |\n");
            for v in violations {
                let refs: Vec<String> = v.element_refs.iter().map(|r| escape_markdown(&r.to_string())).collect();
                let invariant = v.invariant_id.as_ref().map(|id| escape_markdown(&id.to_string())).unwrap_or_default();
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

/// Loads `.canvas/` as committed at `rev`; `None` when that revision has none.
fn load_at(repo: &Repo, rev: &str) -> Result<Option<Loaded>, Error> {
    let app = repo.canvas_repo();
    let Some(tree) = app.canvas_tree(rev)? else {
        return Ok(None);
    };
    let files = app.read_canvas(&tree)?;
    let canvas = deserialize_canvas(&files)?.canvas;
    let default_branch = canvas.manifest.as_ref().and_then(|m| m.project().default_branch.clone());
    let conventions = canvas.manifest.map(|m| m.conventions().clone()).unwrap_or_default();
    Ok(Some(Loaded { model: canvas.model, rules: canvas.rules, conventions, default_branch }))
}

/// Compares the model at `head` with the one at `base`; with no `base`, the default branch is
/// the base. A revision without `.canvas/` counts as an empty model for the base (a branch that
/// introduces the model adds everything) and is an error for the head.
pub fn diff_revisions(repo: &Repo, base: Option<&str>, head: &str, reporter: &Reporter) -> Result<DiffReport, Error> {
    let head_loaded = load_at(repo, head)?.ok_or_else(|| Error::NoCanvas(format!("revision {head}")))?;
    let base_name = match base {
        Some(name) => name.to_string(),
        None => repo.canvas_repo().default_branch(head_loaded.default_branch.as_deref(), None)?,
    };
    let base_model = match load_at(repo, &base_name)? {
        Some(loaded) => loaded.model,
        None => {
            reporter.warn(&format!("{base_name} has no .canvas directory; comparing against an empty model"));
            Model::new()
        }
    };
    let changes = diff(&base_model, &head_loaded.model);
    let (mut added, mut modified, mut removed) = (Vec::new(), Vec::new(), Vec::new());
    for (reference, change) in &changes {
        match change.kind {
            ChangeKind::Added => added.push(reference.to_string()),
            ChangeKind::Modified => modified.push(reference.to_string()),
            ChangeKind::Removed => removed.push(reference.to_string()),
        }
    }
    // The head's rules judge both models: a violation is new when the rules the branch ships find
    // it in the head and not in the base. Rules that exist only in the base are not run, since the
    // branch dropped them on purpose, and a base without rules would otherwise hide every new one.
    let registry = EngineRegistry::with_defaults()?;
    let rule_set = rules::rule_set(&head_loaded.rules, &head_loaded.conventions, &registry, &RuleSelection::All)?;
    let layer = Layer { name: head.to_string(), changes };
    let new_violations = merge_checked(&base_model, &[layer], &rule_set)?.new_violations;
    Ok(DiffReport { base: base_name, head: head.to_string(), added, modified, removed, new_violations })
}
