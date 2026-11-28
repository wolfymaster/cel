//! `cel invariants import`: turns the rules a document states into `invariant` nodes.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use cel_core::{
    CONSTRAINS_EDGE, INVARIANT_KIND, Model, Op, PROP_SEVERITY, PROP_SOURCE, SEVERITY_MUST, SEVERITY_SHOULD,
};

use crate::agent::AgentRunner;
use crate::check::has_heading;
use crate::curate::{CurateReport, execute, load_project};
use crate::curation::{Context, CurateConfig, Task};
use crate::error::Error;
use crate::prompt::{INVARIANTS_TEMPLATE, Retry, node_listing, ops_schema, render, retry_section, vocabulary_json};
use crate::repo::Repo;
use crate::report::Reporter;

/// Id prefix of imported invariants.
pub const INVARIANT_PREFIX: &str = "inv";
/// Invariant prop that says how the rule is verified.
pub const PROP_CHECK: &str = "check";

/// Existing nodes for the prompt: every node by id, kind and name, and for invariants also the
/// source they were imported from and their contract, so the agent can tell what is already
/// recorded.
fn existing_listing(model: &Model) -> String {
    let others = node_listing(&Model {
        nodes: model
            .nodes
            .iter()
            .filter(|(_, n)| n.kind.as_str() != INVARIANT_KIND)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        ..Model::new()
    });
    let invariants: Vec<String> = model
        .nodes
        .values()
        .filter(|n| n.kind.as_str() == INVARIANT_KIND)
        .map(|n| {
            format!(
                "- `{}`: {} (source: {}) {}",
                n.id,
                n.name,
                n.props.get(PROP_SOURCE).map_or("none", String::as_str),
                n.contract
            )
        })
        .collect();
    if invariants.is_empty() {
        return others;
    }
    format!("{others}\n\n### Invariants already recorded\n\nDo not add these again.\n\n{}", invariants.join("\n"))
}

struct InvariantsTask {
    file: String,
    text: String,
}

impl Task for InvariantsTask {
    fn label(&self) -> String {
        format!("invariants:{}", self.file)
    }

    fn id_prefix(&self) -> &str {
        INVARIANT_PREFIX
    }

    fn may_change_existing(&self) -> bool {
        false
    }

    fn idempotent_adds(&self) -> bool {
        true
    }

    fn tags_architecture(&self) -> bool {
        false
    }

    fn prompt(&self, ctx: &Context<'_>, model: &Model, retry: Option<&Retry>) -> Result<String, Error> {
        let values: BTreeMap<&str, String> = BTreeMap::from([
            ("source_file", self.file.clone()),
            ("id_prefix", INVARIANT_PREFIX.to_string()),
            ("ops_schema", ops_schema()?),
            ("vocabulary", vocabulary_json(ctx.manifest)?),
            ("existing", existing_listing(model)),
            ("source_text", self.text.clone()),
            ("retry", retry_section(retry)),
        ]);
        render(INVARIANTS_TEMPLATE, &values)
    }

    fn validate(&self, _ctx: &Context<'_>, base: &Model, next: &Model, ops: &[Op]) -> Vec<String> {
        let mut errors = Vec::new();
        let source_prefix = format!("{}#", self.file);
        for op in ops {
            match op {
                Op::AddNode { node } => {
                    let id = &node.id;
                    if node.kind.as_str() != INVARIANT_KIND {
                        errors.push(format!(
                            "node {id} has kind {:?}; only {INVARIANT_KIND} nodes may be added",
                            node.kind.as_str()
                        ));
                        continue;
                    }
                    match node.props.get(PROP_SOURCE).and_then(|s| s.strip_prefix(&source_prefix)) {
                        None => errors.push(format!("node {id}: prop {PROP_SOURCE} must be {source_prefix}<heading>")),
                        Some(heading) if !has_heading(&self.text, heading) => {
                            errors.push(format!("node {id}: {:?} is not a heading of {}", heading, self.file));
                        }
                        Some(_) => {}
                    }
                    let severity = node.props.get(PROP_SEVERITY).map(String::as_str);
                    if ![Some(SEVERITY_MUST), Some(SEVERITY_SHOULD)].contains(&severity) {
                        errors.push(format!(
                            "node {id}: prop {PROP_SEVERITY} must be {SEVERITY_MUST:?} or {SEVERITY_SHOULD:?}"
                        ));
                    }
                    if node.props.get(PROP_CHECK).is_none_or(|c| c.trim().is_empty()) {
                        errors.push(format!("node {id}: prop {PROP_CHECK} is required (free text, or \"manual\")"));
                    }
                    let constrains_existing = next
                        .edges
                        .values()
                        .any(|e| &e.from == id && e.kind.as_str() == CONSTRAINS_EDGE && base.nodes.contains_key(&e.to));
                    if !constrains_existing {
                        errors.push(format!("node {id} has no {CONSTRAINS_EDGE} edge to an existing node"));
                    }
                }
                Op::AddEdge { edge } if edge.kind.as_str() != CONSTRAINS_EDGE => {
                    errors.push(format!("edge {}: only {CONSTRAINS_EDGE} edges may be added", edge.id));
                }
                _ => {}
            }
        }
        errors
    }

    fn uncovered(&self, _model: &Model) -> Vec<String> {
        Vec::new()
    }
}

/// The repo-relative, `/`-separated path of `file`, which may be given relative to the
/// repository or absolute inside it. Fails with `Usage` for a path outside the repository or one
/// that climbs out of it, and for anything that is not a regular file.
fn repo_relative(repo: &Repo, file: &Path) -> Result<String, Error> {
    let relative = if file.is_absolute() {
        file.strip_prefix(repo.toplevel())
            .map_err(|_| Error::Usage(format!("{} is outside the repository", file.display())))?
            .to_path_buf()
    } else {
        file.to_path_buf()
    };
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(part) => {
                parts.push(part.to_str().ok_or_else(|| Error::NotUtf8(relative.display().to_string()))?.to_string());
            }
            std::path::Component::CurDir => {}
            _ => return Err(Error::Usage(format!("{} must stay inside the repository", file.display()))),
        }
    }
    let name = parts.join("/");
    let meta = fs::symlink_metadata(repo.toplevel().join(&name))
        .map_err(|source| Error::Io { path: repo.toplevel().join(&name), source })?;
    if !meta.is_file() {
        return Err(Error::Usage(format!("{name} is not a regular file")));
    }
    Ok(name)
}

/// Extracts the invariants `file` states into the model, with the same validate-retry-write loop
/// as curation.
pub fn import(
    repo: &Repo,
    file: &Path,
    dry_run: bool,
    config: &CurateConfig,
    runner: &dyn AgentRunner,
    reporter: &Reporter,
) -> Result<CurateReport, Error> {
    let name = repo_relative(repo, file)?;
    let text = repo.read_working_file(&name)?.ok_or_else(|| Error::Usage(format!("{name} does not exist")))?;
    let mut project = load_project(repo)?;
    let task = InvariantsTask { file: name, text };
    let ctx = Context { repo, manifest: &project.manifest, guide: &project.guide, rules: &project.rules, config };
    let report = execute(&ctx, &task, &mut project.model, &mut project.stored, runner, dry_run, reporter)?;
    Ok(CurateReport { units: vec![report] })
}
