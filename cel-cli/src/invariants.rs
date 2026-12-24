//! `cel invariants import`: turns the rules a document states into `invariant` nodes.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use cel_core::{
    CONSTRAINS_EDGE, Edge, INVARIANT_KIND, Id, Model, Node, Op, PROP_SEVERITY, PROP_SOURCE, SEVERITY_MUST,
    SEVERITY_SHOULD, apply_ops, diff, diff_to_ops,
};
use serde::{Deserialize, Serialize};

use crate::agent::AgentRunner;
use crate::check::{heading_set, heading_wanted};
use crate::curate::{CurateReport, UnitReport, UnitStatus, drafting_scope, execute, load_project};
use crate::curation::{Context, CurateConfig, Summary, Task, counts};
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
    /// The headings of `text`, scanned once: every added invariant is checked against them.
    headings: BTreeSet<String>,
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
                        Some(heading) if !self.headings.contains(heading_wanted(heading)) => {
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
    let scope = drafting_scope(repo, &project.manifest)?;
    let headings = heading_set(&text);
    let task = InvariantsTask { file: name, text, headings };
    let ctx = Context {
        repo,
        manifest: &project.manifest,
        guide: &project.guide,
        rules: &project.rules,
        scope: &scope,
        config,
    };
    let report = execute(&ctx, &task, &mut project.model, &mut project.stored, runner, dry_run, reporter)?;
    Ok(CurateReport { units: vec![report] })
}

/// The invariants of a model as a file: what `export` prints and a `.json` import reads.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvariantSet {
    pub invariants: Vec<Node>,
    pub constrains: Vec<Edge>,
}

/// Every invariant node of `model` and the edges that start at one, in id order.
pub fn export(model: &Model) -> InvariantSet {
    let invariants: Vec<Node> = model.nodes.values().filter(|n| n.kind.as_str() == INVARIANT_KIND).cloned().collect();
    let ids: BTreeSet<&Id> = invariants.iter().map(|n| &n.id).collect();
    let constrains = model.edges.values().filter(|e| ids.contains(&e.from)).cloned().collect();
    InvariantSet { invariants, constrains }
}

/// The model with `set` applied. Without `replace` the set only adds: an id the model already
/// holds must hold the same element. With `replace` the model's invariants, and the edges that
/// start at them, become exactly the set's. The swap is one batch of ops, so a set that does not
/// fit changes nothing.
fn apply_set(model: &Model, set: &InvariantSet, replace: bool) -> Result<Model, Vec<String>> {
    let mut errors = Vec::new();
    for node in set.invariants.iter().filter(|n| n.kind.as_str() != INVARIANT_KIND) {
        errors.push(format!(
            "node {} has kind {:?}; only {INVARIANT_KIND} nodes belong in the file",
            node.id,
            node.kind.as_str()
        ));
    }
    let wanted: BTreeSet<&Id> = set.invariants.iter().map(|n| &n.id).collect();
    for edge in &set.constrains {
        if edge.kind.as_str() != CONSTRAINS_EDGE || !wanted.contains(&edge.from) {
            errors.push(format!(
                "edge {}: only {CONSTRAINS_EDGE} edges from the file's invariants belong in the file",
                edge.id
            ));
        }
    }
    if !replace {
        for node in &set.invariants {
            if model.nodes.get(&node.id).is_some_and(|held| held != node) {
                errors.push(format!("node {} differs from the one in the model (use --replace)", node.id));
            }
        }
        for edge in &set.constrains {
            if model.edges.get(&edge.id).is_some_and(|held| held != edge) {
                errors.push(format!("edge {} differs from the one in the model (use --replace)", edge.id));
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let mut ops = Vec::new();
    if replace {
        let current = export(model);
        ops.extend(
            current
                .constrains
                .iter()
                .filter(|e| !set.constrains.contains(e))
                .map(|e| Op::RemoveEdge { id: e.id.clone() }),
        );
        ops.extend(
            current.invariants.iter().filter(|n| !wanted.contains(&n.id)).map(|n| Op::RemoveNode { id: n.id.clone() }),
        );
    }
    let mut next = apply_ops(model, &ops).map_err(|e| vec![e.to_string()])?;
    for node in &set.invariants {
        next.nodes.insert(node.id.clone(), node.clone());
    }
    for edge in &set.constrains {
        next.edges.insert(edge.id.clone(), edge.clone());
    }
    let ops = diff_to_ops(model, &diff(model, &next)).map_err(|e| vec![e.to_string()])?;
    apply_ops(model, &ops).map_err(|e| vec![e.to_string()])
}

/// Reads an exported set from `file` (any readable path) and applies it as `apply_set` says, in
/// one write. No agent runs.
pub fn import_set(file: &Path, replace: bool, dry_run: bool, repo: &Repo) -> Result<CurateReport, Error> {
    let text = fs::read_to_string(file).map_err(|source| Error::Io { path: file.to_path_buf(), source })?;
    let set: InvariantSet = serde_json::from_str(&text)?;
    let project = load_project(repo)?;
    let unit = format!("invariants:{}", file.display());
    let next = match apply_set(&project.model, &set, replace) {
        Ok(next) => next,
        Err(errors) => {
            let failed = UnitReport {
                unit,
                status: UnitStatus::Failed,
                attempts: 0,
                summary: None,
                ops: None,
                files: Vec::new(),
                errors,
            };
            return Ok(CurateReport { units: vec![failed] });
        }
    };
    let ops = diff_to_ops(&project.model, &diff(&project.model, &next)).map_err(|e| Error::Usage(e.to_string()))?;
    let (nodes, edges) = counts(&project.model, &next);
    let files = if dry_run { Vec::new() } else { repo.write_cel(&project.stored, &project.model, &next)?.touched };
    let status = if dry_run { UnitStatus::DryRun } else { UnitStatus::Written };
    let summary = Summary { nodes, edges, warnings: Vec::new(), uncovered: Vec::new() };
    let report =
        UnitReport { unit, status, attempts: 0, summary: Some(summary), ops: Some(ops), files, errors: Vec::new() };
    Ok(CurateReport { units: vec![report] })
}
