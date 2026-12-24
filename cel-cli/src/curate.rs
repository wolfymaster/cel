//! `cel curate`: asks an agent to describe each curation unit of the plan, and writes only
//! what validates.

use std::collections::BTreeMap;

use cel_app::scopes_in;
use cel_core::{CodeScope, Model, Op, RuleDef, RuleName, deserialize_cel};
use serde::Serialize;

use crate::agent::AgentRunner;
use crate::curation::{Context, CurateConfig, Summary, Task, run_task};
use crate::error::Error;
use crate::plan::{Unit, compute_plan};
use crate::prompt::{CURATE_TEMPLATE, Retry, conventions_json, ops_schema, render, retry_section, vocabulary_json};
use crate::repo::{Repo, WorkingModel};
use crate::report::Reporter;

const NO_GUIDE: &str = "(this project has no guide)";
const NO_EXISTING: &str = "(this unit is not in the model yet)";

/// The model of the working tree with its manifest, guide and rules; curation needs them all.
pub struct Project {
    pub manifest: cel_core::Manifest,
    pub guide: String,
    pub model: Model,
    pub rules: BTreeMap<RuleName, RuleDef>,
    /// The stored state `model` was read from, advanced by every write.
    pub stored: WorkingModel,
}

/// Loads the working tree's `.cel/`. Fails with `NoCel` when there is none and with
/// `Usage` for a legacy v0 directory, which has no vocabulary to curate against.
pub fn load_project(repo: &Repo) -> Result<Project, Error> {
    let stored = repo.working_model()?.ok_or_else(|| Error::NoCel(repo.toplevel().display().to_string()))?;
    let cel = deserialize_cel(&stored.files)?.cel;
    let manifest = cel.manifest.ok_or_else(|| {
        Error::Usage("this .cel/ has no cel.json (format v0); run cel init in a repository without one".into())
    })?;
    Ok(Project { manifest, guide: cel.guide.unwrap_or_default(), model: cel.model, rules: cel.rules, stored })
}

/// The code `repo` holds of a project. The tools that draft a model read a whole repository, so in a
/// project that lists codebases it must be exactly one of them, or `NotOneCodebase`.
pub fn drafting_scope(repo: &Repo, manifest: &cel_core::Manifest) -> Result<CodeScope, Error> {
    match scopes_in(repo.cel_repo(), manifest.codebases())?.as_slice() {
        [only] if only.is_whole_repository() => Ok(only.clone()),
        _ => Err(Error::NotOneCodebase),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitStatus {
    Written,
    DryRun,
    Failed,
}

#[derive(Debug, Serialize)]
pub struct UnitReport {
    pub unit: String,
    pub status: UnitStatus,
    pub attempts: u32,
    pub summary: Option<Summary>,
    /// The ops that were (or, in a dry run, would be) applied, with final ids.
    pub ops: Option<Vec<Op>>,
    /// Repo-relative files written or removed.
    pub files: Vec<String>,
    /// Why the unit failed.
    pub errors: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct CurateReport {
    pub units: Vec<UnitReport>,
}

impl CurateReport {
    pub fn failed(&self) -> bool {
        self.units.iter().any(|u| u.status == UnitStatus::Failed)
    }

    pub fn render_text(&self) -> Result<String, Error> {
        let mut text = String::new();
        for unit in &self.units {
            let status = match unit.status {
                UnitStatus::Written => "written",
                UnitStatus::DryRun => "dry run",
                UnitStatus::Failed => "failed",
            };
            text.push_str(&format!("{} [{status}] after {} attempt(s)\n", unit.unit, unit.attempts));
            if let Some(s) = &unit.summary {
                text.push_str(&format!(
                    "  nodes +{} ~{} -{}, edges +{} ~{} -{}\n",
                    s.nodes.added, s.nodes.modified, s.nodes.removed, s.edges.added, s.edges.modified, s.edges.removed
                ));
                for (label, items) in [("warning", &s.warnings), ("not covered", &s.uncovered)] {
                    for item in items {
                        text.push_str(&format!("  {label}: {item}\n"));
                    }
                }
            }
            for error in &unit.errors {
                text.push_str(&format!("  error: {error}\n"));
            }
            for file in &unit.files {
                text.push_str(&format!("  wrote {file}\n"));
            }
            if unit.status == UnitStatus::DryRun
                && let Some(ops) = &unit.ops
            {
                text.push_str(&format!("  ops: {}\n", serde_json::to_string_pretty(&serde_json::to_value(ops)?)?));
            }
        }
        Ok(text)
    }
}

/// Runs `task` against `model`; unless `dry_run`, writes a validated result, and either way
/// carries it forward in `model` so later tasks see it.
pub fn execute(
    ctx: &Context<'_>,
    task: &dyn Task,
    model: &mut Model,
    stored: &mut WorkingModel,
    runner: &dyn AgentRunner,
    dry_run: bool,
    reporter: &Reporter,
) -> Result<UnitReport, Error> {
    let attempted = run_task(ctx, task, model, runner, reporter)?;
    let unit = task.label();
    match attempted.result {
        Ok(accepted) => {
            let files = if dry_run {
                Vec::new()
            } else {
                match ctx.repo.write_cel(stored, model, &accepted.model) {
                    Ok(written) => {
                        *stored = written.model;
                        written.touched
                    }
                    Err(e) => {
                        return Ok(failed(unit, attempted.attempts, vec![format!("could not write the result: {e}")]));
                    }
                }
            };
            *model = accepted.model;
            Ok(UnitReport {
                unit,
                status: if dry_run { UnitStatus::DryRun } else { UnitStatus::Written },
                attempts: attempted.attempts,
                summary: Some(accepted.summary),
                ops: Some(accepted.ops),
                files,
                errors: Vec::new(),
            })
        }
        Err(errors) => Ok(failed(unit, attempted.attempts, errors)),
    }
}

fn failed(unit: String, attempts: u32, errors: Vec<String>) -> UnitReport {
    UnitReport { unit, status: UnitStatus::Failed, attempts, summary: None, ops: None, files: Vec::new(), errors }
}

/// Which units a run covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selection {
    All,
    /// A unit id (`component:web`) or its id prefix (`web`).
    One(String),
}

#[derive(Clone, Debug)]
pub struct CurateOptions {
    pub selection: Selection,
    pub update: bool,
    pub dry_run: bool,
    pub config: CurateConfig,
}

fn select(units: Vec<Unit>, selection: &Selection) -> Result<Vec<Unit>, Error> {
    match selection {
        Selection::All => Ok(units),
        Selection::One(wanted) => {
            let known = units.iter().map(|u| format!("{} ({})", u.id, u.id_prefix)).collect::<Vec<_>>().join(", ");
            let found: Vec<Unit> = units.into_iter().filter(|u| &u.id == wanted || &u.id_prefix == wanted).collect();
            if found.is_empty() {
                return Err(Error::Usage(format!("no unit {wanted:?} in the plan; units are: {known}")));
            }
            Ok(found)
        }
    }
}

fn area_rule(manifest: &cel_core::Manifest) -> String {
    if manifest.vocabulary().areas.is_empty() {
        "This project declares no areas: do not add `area:` tags.".to_string()
    } else {
        "Give every node exactly one tag `area:<name>`, where `<name>` is one of the declared areas.".to_string()
    }
}

struct CurateTask {
    unit: Unit,
    update: bool,
    separator: char,
}

impl CurateTask {
    fn prefix_with_separator(&self) -> String {
        format!("{}{}", self.unit.id_prefix, self.separator)
    }

    fn own_nodes<'a>(&self, model: &'a Model) -> impl Iterator<Item = &'a cel_core::Node> {
        let prefix = self.prefix_with_separator();
        model.nodes.values().filter(move |n| n.id.as_str().starts_with(&prefix))
    }
}

impl CurateTask {
    /// Another codebase the unit's own nodes point into: two repositories can have a unit of the
    /// same name, and curating one must not change the nodes of the other.
    fn other_codebase<'a>(&self, model: &'a Model, scope: &CodeScope) -> Option<&'a str> {
        let refs = self.own_nodes(model).flat_map(|node| &node.code_refs);
        refs.filter(|r| scope.in_repository(r).is_none()).find_map(|r| r.codebase.as_deref())
    }
}

impl Task for CurateTask {
    fn label(&self) -> String {
        self.unit.id.clone()
    }

    fn id_prefix(&self) -> &str {
        &self.unit.id_prefix
    }

    fn may_change_existing(&self) -> bool {
        self.update
    }

    fn prompt(&self, ctx: &Context<'_>, model: &Model, retry: Option<&Retry>) -> Result<String, Error> {
        let prefix = self.prefix_with_separator();
        let mode = if self.update {
            "The unit is already in the model (shown below). Bring it up to date with the repository: \
             keep the ids of elements that still exist, use `update_node`, `update_edge`, `remove_node` and \
             `remove_edge` for changes, and `add_node` and `add_edge` for what is missing."
                .to_string()
        } else {
            format!(
                "The unit is not in the model yet. Add the nodes and edges that describe its architecture, with \
                 at most {} nodes. Only `add_node` and `add_edge` ops are needed.",
                self.unit.budget.max_nodes
            )
        };
        let existing = if self.update {
            let nodes: Vec<_> = self.own_nodes(model).collect();
            let edges: Vec<_> = model
                .edges
                .values()
                .filter(|e| {
                    e.id.as_str().starts_with(&prefix)
                        || e.from.as_str().starts_with(&prefix)
                        || e.to.as_str().starts_with(&prefix)
                })
                .collect();
            if nodes.is_empty() && edges.is_empty() {
                NO_EXISTING.to_string()
            } else {
                let value = serde_json::json!({"nodes": nodes, "edges": edges});
                format!("```json\n{}\n```", serde_json::to_string_pretty(&value)?)
            }
        } else {
            NO_EXISTING.to_string()
        };
        let guide = if ctx.guide.trim().is_empty() { NO_GUIDE.to_string() } else { ctx.guide.to_string() };
        let values: BTreeMap<&str, String> = BTreeMap::from([
            ("mode", mode),
            ("id_prefix", self.unit.id_prefix.clone()),
            ("area_rule", area_rule(ctx.manifest)),
            ("ops_schema", ops_schema()?),
            ("vocabulary", vocabulary_json(ctx.manifest)?),
            ("conventions", conventions_json(ctx.manifest)?),
            ("guide", guide),
            ("unit", serde_json::to_string_pretty(&serde_json::to_value(&self.unit)?)?),
            ("existing", existing),
            ("retry", retry_section(retry)),
        ]);
        render(CURATE_TEMPLATE, &values)
    }

    fn validate(&self, _ctx: &Context<'_>, _base: &Model, next: &Model, _ops: &[Op]) -> Vec<String> {
        let count = self.own_nodes(next).count();
        let budget = self.unit.budget.max_nodes as usize;
        if count > budget {
            return vec![format!("the unit has {count} nodes, over its budget of {budget}")];
        }
        Vec::new()
    }

    fn uncovered(&self, model: &Model) -> Vec<String> {
        let refs: Vec<&str> = self.own_nodes(model).flat_map(|n| n.code_refs.iter().map(|r| r.path.as_str())).collect();
        let covered = |item: &str, dir: &str| {
            refs.iter().any(|r| {
                item == *r
                    || item.starts_with(&format!("{r}/"))
                    || (!dir.is_empty() && r.starts_with(&format!("{dir}/")))
            })
        };
        let mut left_out = Vec::new();
        for path in &self.unit.facts.entrypoints {
            if !covered(path, "") {
                left_out.push(format!("entrypoint {path} is not referenced by any node"));
            }
        }
        for manifest in &self.unit.facts.manifests {
            if !covered(&manifest.path, &manifest.dir) {
                left_out.push(format!("build manifest {} is not referenced by any node", manifest.path));
            }
        }
        left_out
    }
}

/// Curates the selected units one after the other, each against the model the previous one left.
pub fn curate(
    repo: &Repo,
    options: &CurateOptions,
    runner: &dyn AgentRunner,
    reporter: &Reporter,
) -> Result<CurateReport, Error> {
    options.config.validate()?;
    let mut project = load_project(repo)?;
    let scope = drafting_scope(repo, &project.manifest)?;
    let units = select(compute_plan(repo, reporter)?.units, &options.selection)?;
    let separator = project.manifest.conventions().ids.separator;
    let mut report = CurateReport { units: Vec::new() };
    for unit in units {
        let task = CurateTask { unit, update: options.update, separator };
        if !options.update && task.own_nodes(&project.model).next().is_some() {
            report.units.push(failed(
                task.label(),
                0,
                vec!["the unit is already in the model; pass --update to revise it".to_string()],
            ));
            continue;
        }
        if let Some(other) = task.other_codebase(&project.model, &scope) {
            report.units.push(failed(
                task.label(),
                0,
                vec![format!(
                    "the ids starting with {} are used by nodes of codebase {other}",
                    task.prefix_with_separator()
                )],
            ));
            continue;
        }
        let ctx = Context {
            repo,
            manifest: &project.manifest,
            guide: &project.guide,
            rules: &project.rules,
            scope: &scope,
            config: &options.config,
        };
        // One unit failing for any reason must not lose the reports of the units before it.
        let unit_report =
            execute(&ctx, &task, &mut project.model, &mut project.stored, runner, options.dry_run, reporter)
                .unwrap_or_else(|e| failed(task.label(), 0, vec![e.to_string()]));
        report.units.push(unit_report);
    }
    Ok(report)
}
