//! The loop shared by every agent-driven change to the model: prompt, parse, canonicalise ids,
//! apply to a scratch copy, validate, and retry with the exact errors. Only a validated result is
//! ever returned for writing.

use std::collections::{BTreeMap, BTreeSet};

use cel_core::{
    ChangeKind, CodeScope, Edge, INVARIANT_KIND, Id, IdRules, Layer, Manifest, Model, Node, Op, PROP_SOURCE,
    PROP_SOURCE_CODEBASE, Ref, RuleDef, RuleName, RuleSeverity, Severity, apply_ops, diff, slug_id,
};
use cel_rules::{EngineRegistry, RuleSet, merge_checked};
use serde::Serialize;

use crate::agent::AgentRunner;
use crate::check::{Severity as IssueSeverity, code_ref_issues};
use crate::error::Error;
use crate::prompt::{MAX_SHOWN_ERRORS, Retry, capped_lines};
use crate::repo::Repo;
use crate::report::Reporter;
use crate::rules::render_violation;

/// Default number of times the agent may answer before a unit is given up on.
pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;
/// Longest part of a bad answer quoted back in an error.
const QUOTE_CHARS: usize = 60;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurateConfig {
    /// Answers the agent gets per unit, the first included.
    pub max_attempts: u32,
}

impl Default for CurateConfig {
    fn default() -> Self {
        Self { max_attempts: DEFAULT_MAX_ATTEMPTS }
    }
}

impl CurateConfig {
    pub fn validate(&self) -> Result<(), Error> {
        if self.max_attempts == 0 {
            return Err(Error::InvalidConfig("max_attempts must be at least 1".into()));
        }
        Ok(())
    }
}

/// What a task may see: the repository and the project's own rules.
pub struct Context<'a> {
    pub repo: &'a Repo,
    pub manifest: &'a Manifest,
    pub guide: &'a str,
    /// The architecture rules of `.cel/rules/`, which every accepted change must keep.
    pub rules: &'a BTreeMap<RuleName, RuleDef>,
    /// Which references of the model are into this repository.
    pub scope: &'a CodeScope,
    pub config: &'a CurateConfig,
}

/// One kind of agent-driven change. The loop owns everything common; a task supplies its prompt
/// and the rules that are its own.
pub trait Task {
    /// Names the task in reports.
    fn label(&self) -> String;
    /// New element ids are placed under this prefix, and elements under it are the task's own.
    fn id_prefix(&self) -> &str;
    /// Whether the agent may update or remove elements that already exist.
    fn may_change_existing(&self) -> bool;
    /// The prompt for one attempt; `retry` describes the rejected attempt before it.
    fn prompt(&self, ctx: &Context<'_>, model: &Model, retry: Option<&Retry>) -> Result<String, Error>;
    /// Task-specific errors for the model that `ops` would produce.
    fn validate(&self, ctx: &Context<'_>, base: &Model, next: &Model, ops: &[Op]) -> Vec<String>;
    /// Whether adding an element that is already in the model with the same `source` is a no-op,
    /// so running the task twice changes nothing.
    fn idempotent_adds(&self) -> bool {
        false
    }
    /// Whether the task places nodes in the architecture, so the tool tags their levels and the
    /// agent tags their areas.
    fn tags_architecture(&self) -> bool {
        true
    }
    /// What the task's inputs held that `model` does not cover.
    fn uncovered(&self, model: &Model) -> Vec<String>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub added: usize,
    pub modified: usize,
    pub removed: usize,
}

/// The review summary of one accepted change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub nodes: Counts,
    pub edges: Counts,
    pub warnings: Vec<String>,
    pub uncovered: Vec<String>,
}

#[derive(Debug)]
pub struct Accepted {
    pub model: Model,
    /// The ops that were applied, with final ids.
    pub ops: Vec<Op>,
    pub summary: Summary,
}

#[derive(Debug)]
pub struct Attempted {
    pub attempts: u32,
    /// The accepted change, or the errors of the last rejected answer.
    pub result: Result<Accepted, Vec<String>>,
}

/// True when `id` belongs to the task: it sits under the task's prefix.
fn in_prefix(prefix_with_separator: &str, id: &Id) -> bool {
    id.as_str().starts_with(prefix_with_separator)
}

fn quote(text: &str) -> String {
    let head: String = text.chars().take(QUOTE_CHARS).collect();
    if head.chars().count() < text.chars().count() { format!("{head:?}...") } else { format!("{head:?}") }
}

/// Reads the agent's answer as a JSON array of ops, tolerating whitespace around it and nothing
/// else. Returns every problem found, one per bad op.
pub fn parse_ops(answer: &str) -> Result<Vec<Op>, Vec<String>> {
    let text = answer.trim();
    if !text.starts_with('[') {
        return Err(vec![format!(
            "the answer must be a JSON array of ops and nothing else (no prose, no code fence); it starts with {}",
            quote(text)
        )]);
    }
    let values: Vec<serde_json::Value> =
        serde_json::from_str(text).map_err(|e| vec![format!("the answer is not a valid JSON array: {e}")])?;
    if values.is_empty() {
        return Err(vec!["the answer has no ops".to_string()]);
    }
    let mut ops = Vec::new();
    let mut errors = Vec::new();
    for (index, value) in values.into_iter().enumerate() {
        match serde_json::from_value::<Op>(value) {
            Ok(op) => ops.push(op),
            Err(e) => errors.push(format!("op {index}: {e}")),
        }
    }
    if errors.is_empty() { Ok(ops) } else { Err(errors) }
}

fn remap(id: &Id, map: &BTreeMap<Id, Id>) -> Id {
    map.get(id).cloned().unwrap_or_else(|| id.clone())
}

/// `id` without the task's own prefix, so ids derived from other ids do not repeat it.
fn without_prefix<'a>(prefix_with_separator: &str, id: &'a Id) -> &'a str {
    id.as_str().strip_prefix(prefix_with_separator).unwrap_or(id.as_str())
}

/// Replaces the agent's temporary ids with final ones, deterministically: a node's id is the
/// slug of its name under `prefix`; an edge's id is the slug of "from kind to" (each end without
/// the prefix), computed once every node id is final so op order cannot change it. Ids that
/// already exist in `base` are kept. Every reference is rewritten. Two new elements that would
/// share an id, or one that would take an existing id, are errors; with `idempotent`, an add
/// that restates an existing element (same `source` prop, or the same edge) is dropped instead.
pub fn canonicalise(
    ops: Vec<Op>,
    base: &Model,
    prefix: &str,
    rules: &IdRules,
    idempotent: bool,
) -> Result<Vec<Op>, Vec<String>> {
    let own = format!("{prefix}{}", rules.separator);
    let mut nodes: BTreeMap<Id, Id> = BTreeMap::new();
    let mut edges: BTreeMap<Id, Id> = BTreeMap::new();
    let mut claimed_nodes: BTreeSet<Id> = BTreeSet::new();
    let mut claimed_edges: BTreeSet<Id> = BTreeSet::new();
    let mut dropped: BTreeSet<usize> = BTreeSet::new();
    let mut errors = Vec::new();
    for (index, op) in ops.iter().enumerate() {
        let Op::AddNode { node } = op else { continue };
        if base.nodes.contains_key(&node.id) {
            continue;
        }
        let id = match slug_id(prefix, &node.name, rules) {
            Ok(id) => id,
            Err(e) => {
                errors.push(format!("op {index}: cannot derive an id for node {:?}: {e}", node.name));
                continue;
            }
        };
        if nodes.contains_key(&node.id) {
            errors.push(format!("op {index}: temporary id {} is used by two added nodes", node.id));
        } else if let Some(existing) = base.nodes.get(&id) {
            let source = |n: &Node| n.props.get(PROP_SOURCE).cloned();
            match (idempotent, source(existing)) {
                (true, Some(found))
                    if source(node).as_ref() == Some(&found)
                        && node.props.get(PROP_SOURCE_CODEBASE) == existing.props.get(PROP_SOURCE_CODEBASE) =>
                {
                    nodes.insert(node.id.clone(), id);
                    dropped.insert(index);
                }
                (true, found) => errors.push(format!(
                    "op {index}: node {:?} would get id {id}, which is already imported (source {}); \
                     do not add it again",
                    node.name,
                    found.as_deref().unwrap_or("unknown")
                )),
                (false, _) => errors.push(format!(
                    "op {index}: node {:?} would get id {id}, which is already taken; give it a distinct name",
                    node.name
                )),
            }
        } else if !claimed_nodes.insert(id.clone()) {
            errors.push(format!(
                "op {index}: node {:?} would get id {id}, which is already taken; give it a distinct name",
                node.name
            ));
        } else {
            nodes.insert(node.id.clone(), id);
        }
    }
    for (index, op) in ops.iter().enumerate() {
        let Op::AddEdge { edge } = op else { continue };
        if base.edges.contains_key(&edge.id) {
            continue;
        }
        let (from, to) = (remap(&edge.from, &nodes), remap(&edge.to, &nodes));
        let label = format!("{} {} {}", without_prefix(&own, &from), edge.kind.as_str(), without_prefix(&own, &to));
        let id = match slug_id(prefix, &label, rules) {
            Ok(id) => id,
            Err(e) => {
                errors.push(format!("op {index}: cannot derive an id for the edge {label:?}: {e}"));
                continue;
            }
        };
        // An edge the model already holds under another id (one minted before ids of shortened
        // labels carried a hash) is the same edge, so restating it stays a no-op.
        let restated =
            || base.edges.values().find(|e| e.from == from && e.to == to && e.kind == edge.kind).map(|e| e.id.clone());
        if edges.contains_key(&edge.id) {
            errors.push(format!("op {index}: temporary id {} is used by two added edges", edge.id));
        } else if let Some(existing_id) = restated().filter(|existing| idempotent && *existing != id) {
            edges.insert(edge.id.clone(), existing_id);
            dropped.insert(index);
        } else if let Some(existing) = base.edges.get(&id) {
            let same = existing.from == from && existing.to == to && existing.kind == edge.kind;
            if idempotent && same {
                edges.insert(edge.id.clone(), id);
                dropped.insert(index);
            } else {
                errors.push(format!(
                    "op {index}: edge {from} {} {to} would get id {id}, which is already taken (a duplicate edge?)",
                    edge.kind.as_str()
                ));
            }
        } else if !claimed_edges.insert(id.clone()) {
            errors.push(format!(
                "op {index}: edge {from} {} {to} would get id {id}, which is already taken (a duplicate edge?)",
                edge.kind.as_str()
            ));
        } else {
            edges.insert(edge.id.clone(), id);
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(ops
        .into_iter()
        .enumerate()
        .filter(|(index, _)| !dropped.contains(index))
        .map(|(_, op)| rewrite(op, &nodes, &edges))
        .collect())
}

/// Tags every added node with `level:<depth>`, the depth being its place in the parent chain
/// (top level is 1), replacing any level tag the agent wrote. Nodes whose parent is unknown are
/// left alone; applying the ops reports that.
pub fn assign_levels(ops: Vec<Op>, base: &Model) -> Vec<Op> {
    const LEVEL_TAG_PREFIX: &str = "level:";
    let mut added: BTreeMap<Id, u32> = BTreeMap::new();
    let depth_in_base = |id: &Id| {
        let mut depth = 0u32;
        let mut at = Some(id);
        while let Some(current) = at {
            let node = base.nodes.get(current)?;
            depth += 1;
            at = node.parent_id.as_ref();
        }
        Some(depth)
    };
    ops.into_iter()
        .map(|op| match op {
            Op::AddNode { mut node } => {
                let depth = match &node.parent_id {
                    None => Some(1),
                    Some(parent) => added.get(parent).copied().or_else(|| depth_in_base(parent)).map(|d| d + 1),
                };
                if let Some(depth) = depth {
                    added.insert(node.id.clone(), depth);
                    node.tags.retain(|t| !t.starts_with(LEVEL_TAG_PREFIX));
                    node.tags.push(format!("{LEVEL_TAG_PREFIX}{depth}"));
                }
                Op::AddNode { node }
            }
            other => other,
        })
        .collect()
}

fn rewrite(op: Op, nodes: &BTreeMap<Id, Id>, edges: &BTreeMap<Id, Id>) -> Op {
    match op {
        Op::AddNode { mut node } => {
            node.id = remap(&node.id, nodes);
            node.parent_id = node.parent_id.map(|p| remap(&p, nodes));
            Op::AddNode { node }
        }
        Op::UpdateNode { id, mut patch } => {
            patch.parent_id = patch.parent_id.map(|inner| inner.map(|p| remap(&p, nodes)));
            Op::UpdateNode { id: remap(&id, nodes), patch }
        }
        Op::RemoveNode { id } => Op::RemoveNode { id: remap(&id, nodes) },
        Op::AddEdge { edge } => Op::AddEdge {
            edge: Edge {
                id: remap(&edge.id, edges),
                from: remap(&edge.from, nodes),
                to: remap(&edge.to, nodes),
                ..edge
            },
        },
        Op::UpdateEdge { id, mut patch } => {
            patch.from = patch.from.map(|f| remap(&f, nodes));
            patch.to = patch.to.map(|t| remap(&t, nodes));
            Op::UpdateEdge { id: remap(&id, edges), patch }
        }
        Op::RemoveEdge { id } => Op::RemoveEdge { id: remap(&id, edges) },
        Op::SetMachine { node, chart } => Op::SetMachine { node: remap(&node, nodes), chart },
        Op::RemoveMachine { node } => Op::RemoveMachine { node: remap(&node, nodes) },
    }
}

/// Lower-cased letters and digits only, so "Auth Service" and "auth-service" read as one name.
fn normalised(name: &str) -> String {
    name.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect()
}

fn edge_in_scope(prefix: &str, edge: &Edge) -> bool {
    in_prefix(prefix, &edge.id) || in_prefix(prefix, &edge.from) || in_prefix(prefix, &edge.to)
}

/// Who may be touched, by the ops alone: new nodes sit under the prefix, new edges touch the
/// task, and changes to existing elements stay inside it (and only when the task allows them).
/// A machine may be set on a node created by the same ops; anywhere else it counts as a change
/// to an existing element.
fn scope_errors(task: &dyn Task, prefix: &str, base: &Model, ops: &[Op]) -> Vec<String> {
    let created: BTreeSet<&Id> = ops
        .iter()
        .filter_map(|op| match op {
            Op::AddNode { node } => Some(&node.id),
            _ => None,
        })
        .collect();
    let mut errors = Vec::new();
    for (index, op) in ops.iter().enumerate() {
        let mut fail = |message: String| errors.push(format!("op {index}: {message}"));
        match op {
            Op::AddNode { node } if !in_prefix(prefix, &node.id) => {
                fail(format!("new node {} is not under the id prefix {prefix}", node.id));
            }
            Op::AddEdge { edge } if !in_prefix(prefix, &edge.from) && !in_prefix(prefix, &edge.to) => {
                fail(format!("edge {} {} {} touches no node of this unit", edge.from, edge.kind.as_str(), edge.to));
            }
            Op::SetMachine { node, .. } if created.contains(node) => {}
            Op::UpdateNode { id, .. }
            | Op::RemoveNode { id }
            | Op::SetMachine { node: id, .. }
            | Op::RemoveMachine { node: id } => {
                if !task.may_change_existing() {
                    fail("this task may only add elements".to_string());
                } else if !in_prefix(prefix, id) {
                    fail(format!("node {id} is not part of this unit"));
                }
            }
            Op::UpdateEdge { id, .. } | Op::RemoveEdge { id } => {
                let owned = base.edges.get(id).is_some_and(|e| edge_in_scope(prefix, e));
                if !task.may_change_existing() {
                    fail("this task may only add elements".to_string());
                } else if !owned {
                    fail(format!("edge {id} is not part of this unit"));
                }
            }
            _ => {}
        }
    }
    errors
}

fn finding_key(finding: &cel_core::Finding) -> (String, String, String) {
    (
        finding.rule.to_string(),
        finding.subject.as_ref().map(ToString::to_string).unwrap_or_default(),
        finding.message.clone(),
    )
}

/// Model rules and shared invariants of the result: cel-core findings on the task's own
/// elements that the change introduced, duplicate meanings, and unresolvable code refs.
fn model_issues(
    ctx: &Context<'_>,
    task: &dyn Task,
    prefix: &str,
    base: &Model,
    next: &Model,
    reporter: &Reporter,
) -> Result<(Vec<String>, Vec<String>), Error> {
    let (mut errors, mut warnings) = (Vec::new(), Vec::new());
    let before: BTreeSet<_> = cel_core::check(ctx.manifest, base).iter().map(finding_key).collect();
    for finding in cel_core::check(ctx.manifest, next) {
        let owned = match &finding.subject {
            Some(Ref::Node(id)) => in_prefix(prefix, id),
            Some(Ref::Edge(id)) => next.edges.get(id).is_some_and(|e| edge_in_scope(prefix, e)),
            Some(Ref::Machine(id)) => in_prefix(prefix, id),
            None => false,
        };
        if !owned || before.contains(&finding_key(&finding)) {
            continue;
        }
        let subject = finding.subject.as_ref().map(|s| format!(" on {s}")).unwrap_or_default();
        let line = format!("rule {}{subject}: {}", finding.rule, finding.message);
        match finding.severity {
            Severity::Error => errors.push(line),
            Severity::Warning => warnings.push(line),
        }
    }

    if task.tags_architecture() && !ctx.manifest.vocabulary().areas.is_empty() {
        for (reference, change) in diff(base, next) {
            if let (Ref::Node(id), ChangeKind::Added) = (reference, change.kind)
                && next.nodes.get(&id).is_some_and(|n| !n.tags.iter().any(|t| t.starts_with("area:")))
            {
                warnings.push(format!("node {id} has no area: tag, though the project declares areas"));
            }
        }
    }

    let mut names: BTreeMap<(Option<&Id>, String), Vec<&Id>> = BTreeMap::new();
    for node in next.nodes.values().filter(|n| in_prefix(prefix, &n.id)) {
        names.entry((node.parent_id.as_ref(), normalised(&node.name))).or_default().push(&node.id);
    }
    for ((parent, name), ids) in names.into_iter().filter(|(_, ids)| ids.len() > 1) {
        let parent = parent.map_or("the top level".to_string(), |p| format!("node {p}"));
        let list = ids.iter().map(|i| i.as_str()).collect::<Vec<_>>().join(", ");
        errors.push(format!("nodes {list} have the same name ({name}) under {parent}"));
    }
    let mut triples: BTreeMap<(&Id, &str, &Id), Vec<&Id>> = BTreeMap::new();
    for edge in next.edges.values().filter(|e| edge_in_scope(prefix, e)) {
        triples.entry((&edge.from, edge.kind.as_str(), &edge.to)).or_default().push(&edge.id);
    }
    for ((from, kind, to), ids) in triples.into_iter().filter(|(_, ids)| ids.len() > 1) {
        let list = ids.iter().map(|i| i.as_str()).collect::<Vec<_>>().join(", ");
        errors.push(format!("edges {list} are all {from} {kind} {to}"));
    }

    let mut touched = Model::new();
    for (reference, change) in diff(base, next) {
        if let (Ref::Node(id), true) = (reference, change.kind != ChangeKind::Removed)
            && let Some(node) = next.nodes.get(&id)
        {
            touched.nodes.insert(id, node.clone());
        }
    }
    for issue in code_ref_issues(ctx.repo, &touched, std::slice::from_ref(ctx.scope), reporter)? {
        let line = match &issue.subject {
            Some(subject) => format!("{subject}: {}", issue.message),
            None => issue.message.clone(),
        };
        match issue.severity {
            IssueSeverity::Error => errors.push(line),
            IssueSeverity::Warning => warnings.push(line),
        }
    }
    Ok((errors, warnings))
}

/// The architecture rule violations `next` has and `base` does not, matched as a merge matches
/// them: a `must` is an error, a `should` a warning.
fn rule_issues(
    ctx: &Context<'_>,
    task: &dyn Task,
    base: &Model,
    next: &Model,
) -> Result<(Vec<String>, Vec<String>), Error> {
    let (mut errors, mut warnings) = (Vec::new(), Vec::new());
    let registry = EngineRegistry::with_defaults()?;
    let rule_set = RuleSet::new(ctx.rules, ctx.manifest.conventions(), &registry);
    let layer = Layer { name: task.label(), changes: diff(base, next) };
    for violation in merge_checked(base, &[layer], &rule_set)?.new_violations {
        let line = format!("rule {}", render_violation(&violation).trim_end());
        match violation.severity {
            RuleSeverity::Must => errors.push(line),
            RuleSeverity::Should => warnings.push(line),
        }
    }
    Ok((errors, warnings))
}

pub(crate) fn counts(base: &Model, next: &Model) -> (Counts, Counts) {
    let (mut nodes, mut edges) = (Counts::default(), Counts::default());
    for (reference, change) in diff(base, next) {
        let target = match reference {
            Ref::Node(_) => &mut nodes,
            Ref::Edge(_) => &mut edges,
            Ref::Machine(_) => continue,
        };
        match change.kind {
            ChangeKind::Added => target.added += 1,
            ChangeKind::Modified => target.modified += 1,
            ChangeKind::Removed => target.removed += 1,
        }
    }
    (nodes, edges)
}

/// Says `codebase` in every reference `op` writes. The agent reads one repository, so whatever it
/// refers to is there.
fn name_refs(op: &mut Op, codebase: &str) {
    let (refs, props) = match op {
        Op::AddNode { node } => {
            let props = (node.kind.as_str() == INVARIANT_KIND).then_some(&mut node.props);
            (Some(&mut node.code_refs), props)
        }
        Op::UpdateNode { patch, .. } => (patch.code_refs.as_mut(), None),
        _ => return,
    };
    for code_ref in refs.into_iter().flatten() {
        code_ref.codebase = Some(codebase.to_owned());
    }
    if let Some(props) = props {
        props.insert(PROP_SOURCE_CODEBASE.to_owned(), codebase.to_owned());
    }
}

fn judge(
    ctx: &Context<'_>,
    task: &dyn Task,
    base: &Model,
    answer: &str,
    reporter: &Reporter,
) -> Result<Result<Accepted, Vec<String>>, Error> {
    let separator = ctx.manifest.conventions().ids.separator;
    let prefix = format!("{}{separator}", task.id_prefix());
    let mut parsed = match parse_ops(answer) {
        Ok(ops) => ops,
        Err(errors) => return Ok(Err(errors)),
    };
    if let Some(codebase) = ctx.scope.codebase() {
        parsed.iter_mut().for_each(|op| name_refs(op, codebase));
    }
    let rules = &ctx.manifest.conventions().ids;
    let mut ops = match canonicalise(parsed, base, task.id_prefix(), rules, task.idempotent_adds()) {
        Ok(ops) => ops,
        Err(errors) => return Ok(Err(errors)),
    };
    if task.tags_architecture() && !ctx.manifest.vocabulary().levels.is_empty() {
        ops = assign_levels(ops, base);
    }
    let mut errors = scope_errors(task, &prefix, base, &ops);
    let next = match apply_ops(base, &ops) {
        Ok(next) => next,
        Err(e) => {
            errors.push(format!("op {}: {}", e.index, e.source));
            return Ok(Err(errors));
        }
    };
    let (model_errors, mut warnings) = model_issues(ctx, task, &prefix, base, &next, reporter)?;
    errors.extend(model_errors);
    let (rule_errors, rule_warnings) = rule_issues(ctx, task, base, &next)?;
    errors.extend(rule_errors);
    warnings.extend(rule_warnings);
    errors.extend(task.validate(ctx, base, &next, &ops));
    let mut seen = BTreeSet::new();
    errors.retain(|e| seen.insert(e.clone()));
    if !errors.is_empty() {
        return Ok(Err(errors));
    }
    let (nodes, edges) = counts(base, &next);
    let uncovered = task.uncovered(&next);
    Ok(Ok(Accepted { model: next, ops, summary: Summary { nodes, edges, warnings, uncovered } }))
}

/// Asks the agent until an answer validates or `max_attempts` answers are used up. Each rejection
/// is shown (the first `MAX_SHOWN_ERRORS` errors) and fed into the next prompt. A runner that
/// fails outright ends the task at once: a broken agent will not fix itself on a retry. So does
/// an agent that changed the working tree's `.cel/` while it ran: only this tool writes there,
/// and the result of such a run cannot be trusted.
pub fn run_task(
    ctx: &Context<'_>,
    task: &dyn Task,
    base: &Model,
    runner: &dyn AgentRunner,
    reporter: &Reporter,
) -> Result<Attempted, Error> {
    ctx.config.validate()?;
    let working_tree = || ctx.repo.working_cel();
    let mut retry: Option<Retry> = None;
    for attempt in 1..=ctx.config.max_attempts {
        let prompt = task.prompt(ctx, base, retry.as_ref())?;
        let before = working_tree()?;
        let answer = match runner.run(&prompt) {
            Ok(answer) => answer,
            Err(e) => return Ok(Attempted { attempts: attempt, result: Err(vec![format!("the agent failed: {e}")]) }),
        };
        if working_tree()? != before {
            return Ok(Attempted {
                attempts: attempt,
                result: Err(vec![
                    "the agent changed .cel/ while it ran; nothing was written. The agent must only print its \
                     answer"
                        .to_string(),
                ]),
            });
        }
        match judge(ctx, task, base, &answer, reporter)? {
            Ok(accepted) => return Ok(Attempted { attempts: attempt, result: Ok(accepted) }),
            Err(found) => {
                reporter.warn(&format!("{}: attempt {attempt} of {} rejected", task.label(), ctx.config.max_attempts));
                for line in capped_lines(&found, MAX_SHOWN_ERRORS) {
                    reporter.warn(&format!("  {line}"));
                }
                retry = Some(Retry { errors: found, answer });
            }
        }
    }
    let errors = retry.map(|r| r.errors).unwrap_or_default();
    Ok(Attempted { attempts: ctx.config.max_attempts, result: Err(errors) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node_op(id: &str, name: &str, parent: Option<&str>) -> serde_json::Value {
        serde_json::json!({"op": "add_node", "node": {
            "id": id, "kind": "module", "name": name, "parent_id": parent, "tags": [], "contract": "", "code_refs": []}})
    }

    fn edge_op(id: &str, from: &str, to: &str) -> serde_json::Value {
        serde_json::json!({"op": "add_edge", "edge": {"id": id, "from": from, "to": to, "kind": "calls", "label": ""}})
    }

    fn ops_of(values: Vec<serde_json::Value>) -> Vec<Op> {
        parse_ops(&serde_json::to_string(&values).unwrap()).unwrap()
    }

    #[test]
    fn test_parse_ops_table() {
        let good = serde_json::to_string(&vec![node_op("a", "A", None)]).unwrap();
        assert_eq!(parse_ops(&format!("\n  {good}\n\n")).unwrap().len(), 1);
        let cases: [(&str, String, &str); 7] = [
            ("prose", "Here are the ops: []".into(), "no prose"),
            ("code fence", format!("```json\n{good}\n```"), "no code fence"),
            ("object", "{\"op\": \"add_node\"}".into(), "no prose"),
            ("trailing prose", format!("{good} done"), "not a valid JSON array"),
            ("empty array", "[]".into(), "no ops"),
            ("unknown op", "[{\"op\": \"explode\"}]".into(), "op 0:"),
            ("empty answer", String::new(), "starts with"),
        ];
        for (name, answer, needle) in cases {
            let errors = parse_ops(&answer).unwrap_err();
            assert!(errors.iter().any(|e| e.contains(needle)), "{name}: {errors:?}");
        }
        let two_bad = parse_ops("[{\"op\": \"x\"}, {\"op\": \"y\"}]").unwrap_err();
        assert_eq!(two_bad.len(), 2);
    }

    #[test]
    fn test_canonicalise_derives_and_rewrites_ids() {
        let ops = ops_of(vec![
            node_op("t1", "Auth Service", None),
            node_op("t2", "Token Store", Some("t1")),
            edge_op("e1", "t1", "t2"),
        ]);
        let got = canonicalise(ops, &Model::new(), "svc", &IdRules::default(), false).unwrap();
        let Op::AddNode { node: second } = &got[1] else { panic!("{got:?}") };
        assert_eq!(second.id.as_str(), "svc-token-store");
        assert_eq!(second.parent_id.as_ref().map(Id::as_str), Some("svc-auth-service"));
        let Op::AddEdge { edge } = &got[2] else { panic!("{got:?}") };
        assert_eq!(edge.id.as_str(), "svc-auth-service-calls-token-store");
        assert_eq!((edge.from.as_str(), edge.to.as_str()), ("svc-auth-service", "svc-token-store"));
    }

    #[test]
    fn test_canonicalise_edge_ids_do_not_repeat_the_prefix_or_depend_on_op_order() {
        let in_order =
            ops_of(vec![node_op("a", "Order Api", None), node_op("b", "Util", None), edge_op("e", "a", "b")]);
        let edge_first =
            ops_of(vec![edge_op("e", "a", "b"), node_op("a", "Order Api", None), node_op("b", "Util", None)]);
        let edge_id = |ops: Vec<Op>| {
            let got = canonicalise(ops, &Model::new(), "src", &IdRules::default(), false).unwrap();
            got.iter()
                .find_map(|op| match op {
                    Op::AddEdge { edge } => Some(edge.id.to_string()),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(edge_id(in_order), "src-order-api-calls-util");
        assert_eq!(edge_id(edge_first), "src-order-api-calls-util");
    }

    #[test]
    fn test_canonicalise_long_edge_labels_sharing_their_start_get_distinct_ids() {
        let long = "Narration Banner And Badges For The Live Page";
        let ops = ops_of(vec![
            node_op("a", long, None),
            node_op("b", &format!("{long} Header"), None),
            node_op("c", &format!("{long} Footer"), None),
            edge_op("e1", "a", "b"),
            edge_op("e2", "a", "c"),
        ]);
        let got = canonicalise(ops, &Model::new(), "cel-server", &IdRules::default(), false).expect("no collision");
        let ids: BTreeSet<&str> = got
            .iter()
            .filter_map(|op| match op {
                Op::AddEdge { edge } => Some(edge.id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 2, "{ids:?}");
    }

    #[test]
    fn test_canonicalise_idempotent_add_matches_an_edge_kept_under_an_older_id() {
        let mut base = apply_ops(&Model::new(), &ops_of(vec![node_op("p-a", "A", None), node_op("p-b", "B", None)]))
            .expect("nodes");
        let old = ops_of(vec![edge_op("p-a-calls-b-shortened-long-ago", "p-a", "p-b")]);
        base = apply_ops(&base, &old).expect("edge");
        let again = canonicalise(ops_of(vec![edge_op("t", "p-a", "p-b")]), &base, "p", &IdRules::default(), true);
        assert_eq!(again.expect("restated"), Vec::new());
    }

    #[test]
    fn test_assign_levels_follows_the_parent_chain() {
        let ops = ops_of(vec![
            node_op("a", "Top", None),
            node_op("b", "Mid", Some("a")),
            node_op("c", "Leaf", Some("b")),
            node_op("d", "Orphaned", Some("ghost")),
        ]);
        let tagged = assign_levels(ops, &Model::new());
        let tags: Vec<Vec<String>> = tagged
            .iter()
            .map(|op| match op {
                Op::AddNode { node } => node.tags.clone(),
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(tags, [vec!["level:1"], vec!["level:2"], vec!["level:3"], Vec::<&str>::new()]);
    }

    #[test]
    fn test_assign_levels_replaces_the_agents_own_level_tag() {
        let mut ops = ops_of(vec![node_op("a", "Top", None)]);
        if let Op::AddNode { node } = &mut ops[0] {
            node.tags = vec!["level:9".into(), "area:web".into()];
        }
        let Op::AddNode { node } = &assign_levels(ops, &Model::new())[0] else { panic!() };
        assert_eq!(node.tags, ["area:web", "level:1"]);
    }

    #[test]
    fn test_canonicalise_is_deterministic() {
        let make = || ops_of(vec![node_op("zz", "Beta", None), node_op("aa", "Alpha", None), edge_op("q", "aa", "zz")]);
        let first = canonicalise(make(), &Model::new(), "p", &IdRules::default(), false).unwrap();
        let second = canonicalise(make(), &Model::new(), "p", &IdRules::default(), false).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn test_canonicalise_rejects_collisions_and_unnamed_nodes() {
        let cases: [(&str, Vec<serde_json::Value>, &str); 4] = [
            ("same name twice", vec![node_op("a", "Core", None), node_op("b", "core", None)], "already taken"),
            ("same temp id twice", vec![node_op("a", "One", None), node_op("a", "Two", None)], "two added nodes"),
            ("no letters in name", vec![node_op("a", "---", None)], "cannot derive an id"),
            (
                "duplicate edge",
                vec![
                    node_op("a", "One", None),
                    node_op("b", "Two", None),
                    edge_op("e1", "a", "b"),
                    edge_op("e2", "a", "b"),
                ],
                "duplicate edge",
            ),
        ];
        for (name, values, needle) in cases {
            let errors = canonicalise(ops_of(values), &Model::new(), "p", &IdRules::default(), false).unwrap_err();
            assert!(errors.iter().any(|e| e.contains(needle)), "{name}: {errors:?}");
        }
    }

    #[test]
    fn test_canonicalise_keeps_existing_ids() {
        let base = apply_ops(
            &Model::new(),
            &canonicalise(ops_of(vec![node_op("a", "Core", None)]), &Model::new(), "p", &IdRules::default(), false)
                .unwrap(),
        )
        .unwrap();
        let update = serde_json::json!({"op": "update_node", "id": "p-core", "patch": {"contract": "x"}});
        let got = canonicalise(ops_of(vec![update]), &base, "p", &IdRules::default(), false).unwrap();
        assert!(matches!(&got[0], Op::UpdateNode { id, .. } if id.as_str() == "p-core"));
    }

    struct Fake {
        may_change: bool,
    }

    impl Task for Fake {
        fn label(&self) -> String {
            "fake".into()
        }
        fn id_prefix(&self) -> &str {
            "p"
        }
        fn may_change_existing(&self) -> bool {
            self.may_change
        }
        fn prompt(&self, _: &Context<'_>, _: &Model, _: Option<&Retry>) -> Result<String, Error> {
            Ok(String::new())
        }
        fn validate(&self, _: &Context<'_>, _: &Model, _: &Model, _: &[Op]) -> Vec<String> {
            Vec::new()
        }
        fn uncovered(&self, _: &Model) -> Vec<String> {
            Vec::new()
        }
    }

    fn chart() -> cel_core::Statechart {
        serde_json::from_value(serde_json::json!({"root": {
            "id": "root", "name": "Root", "kind": "atomic", "initial": null,
            "entry": [], "exit": [], "transitions": [], "states": []}}))
        .unwrap()
    }

    #[test]
    fn test_scope_errors_machines_follow_the_add_only_rule() {
        let existing = ops_of(vec![node_op("p-chart", "Chart", None)]);
        let base = apply_ops(&Model::new(), &existing).unwrap();
        let set_existing = vec![Op::SetMachine { node: Id::new("p-chart").unwrap(), chart: chart() }];
        let remove_existing = vec![Op::RemoveMachine { node: Id::new("p-chart").unwrap() }];
        let created = vec![
            Op::AddNode {
                node: match &ops_of(vec![node_op("p-new", "New", None)])[0] {
                    Op::AddNode { node } => node.clone(),
                    _ => unreachable!(),
                },
            },
            Op::SetMachine { node: Id::new("p-new").unwrap(), chart: chart() },
        ];
        let add_only = Fake { may_change: false };
        let may_change = Fake { may_change: true };
        assert!(scope_errors(&add_only, "p-", &base, &created).is_empty(), "a machine on a node created here");
        for (name, ops) in [("set on existing", &set_existing), ("remove on existing", &remove_existing)] {
            let errors = scope_errors(&add_only, "p-", &base, ops);
            assert!(errors.iter().any(|e| e.contains("may only add")), "{name}: {errors:?}");
            assert!(scope_errors(&may_change, "p-", &base, ops).is_empty(), "{name}: allowed when changes are");
        }
        let outside = vec![Op::RemoveMachine { node: Id::new("q-x").unwrap() }];
        assert!(scope_errors(&may_change, "p-", &base, &outside)[0].contains("not part of this unit"));
    }

    #[test]
    fn test_quote_truncates() {
        assert_eq!(quote("short"), "\"short\"");
        assert!(quote(&"x".repeat(200)).ends_with("..."));
    }
}
