use std::collections::{BTreeMap, BTreeSet};

use cel_core::{
    ADR_KIND, AdrStatus, Check, Clause, Conventions, EngineId, INVARIANT_KIND, Id, Model, PROP_CHECK, PROP_SEVERITY,
    Ref, RuleDef, RuleName, RuleSeverity, RuleSpec, UNKNOWN_NODE_VIOLATION, UNKNOWN_RULE_VIOLATION, adrs,
};

use crate::engine::EngineRegistry;
use crate::error::Error;
use crate::predicate::KIND_SERVICE;
use crate::violation::Violation;

/// The rule definitions of a cel, ready to run over models.
///
/// An invariant node whose `check` prop is `rule:<name>` is linked to that rule: each violation of
/// the rule is reported once per linking invariant, with that invariant's id and `severity` prop
/// (the rule's own severity when the prop is absent or unparseable; `cel check` already flags
/// such invariants). A rule no invariant links to reports once with its own severity and no
/// invariant.
///
/// An accepted architecture decision record links to a rule the same way and is named in `adr_id`.
/// A proposed or rejected record links to nothing. A superseded one binds no longer: a rule that
/// only superseded records link to does not run, and stays as part of their history.
///
/// Two kinds of violation come from the rule set itself, always with severity `must`, and are
/// reported on every run whatever `select` chose, because they mean the rules cannot be trusted
/// on this model:
/// - `invariant-unknown-rule`: an invariant's `check` names a rule without a file, or is not a
///   valid reference. It flags the invariant node.
/// - `rule-unknown-node`: a clause names a node the checked model lacks, or names a non-service as
///   an owner. It flags no element, and is reported once per linking invariant of the rule (or
///   once without an invariant).
pub struct RuleSet<'a> {
    rules: &'a BTreeMap<RuleName, RuleDef>,
    conventions: &'a Conventions,
    registry: &'a EngineRegistry,
    selection: Option<BTreeSet<RuleName>>,
}

struct Link {
    source: Source,
    severity: Option<RuleSeverity>,
}

/// The node that makes a rule binding.
#[derive(Clone)]
enum Source {
    Invariant(Id),
    Adr(Id),
}

impl Link {
    /// `violation` as reported by this link's node.
    fn claim(&self, violation: Violation) -> Violation {
        match &self.source {
            Source::Invariant(id) => Violation { invariant_id: Some(id.clone()), ..violation },
            Source::Adr(id) => Violation { adr_id: Some(id.clone()), ..violation },
        }
    }
}

/// What the model's invariants and decision records say about the rules.
#[derive(Default)]
struct Linked {
    links: BTreeMap<RuleName, Vec<Link>>,
    /// Rules that only superseded decision records link to.
    retired: BTreeSet<RuleName>,
    /// The violations of references that do not resolve.
    unresolved: Vec<Violation>,
}

impl<'a> RuleSet<'a> {
    pub fn new(
        rules: &'a BTreeMap<RuleName, RuleDef>,
        conventions: &'a Conventions,
        registry: &'a EngineRegistry,
    ) -> Self {
        Self { rules, conventions, registry, selection: None }
    }

    /// Restricts engine runs to the named rules. Fails with `UnknownRule` for a name with no rule
    /// file.
    pub fn select(mut self, names: &[RuleName]) -> Result<Self, Error> {
        if let Some(missing) = names.iter().find(|name| !self.rules.contains_key(*name)) {
            return Err(Error::UnknownRule(missing.clone()));
        }
        self.selection = Some(names.iter().cloned().collect());
        Ok(self)
    }

    /// Evaluates the selected rules (all by default) over `model`, sorted by rule, invariant,
    /// flagged elements, severity and message. Fails with `UnknownEngine` when a selected rule
    /// names an engine that is not registered, instead of skipping it, and with `UnknownRule`
    /// when an engine reports a rule outside the batch it was given.
    pub fn run(&self, model: &Model) -> Result<Vec<Violation>, Error> {
        let Linked { links, retired, unresolved: mut violations } = self.link_rules(model)?;
        let binding = || self.rules.values().filter(|rule| !retired.contains(rule.name()));
        violations.extend(unknown_node_violations(binding(), model, &links)?);
        let mut by_engine: BTreeMap<&EngineId, Vec<&RuleDef>> = BTreeMap::new();
        for rule in binding().filter(|r| self.selection.as_ref().is_none_or(|s| s.contains(r.name()))) {
            by_engine.entry(rule.engine()).or_default().push(rule);
        }
        for (engine, batch) in by_engine {
            for hit in self.registry.get(engine)?.run(model, self.conventions, &batch)? {
                let rule =
                    batch.iter().find(|r| *r.name() == hit.rule).ok_or_else(|| Error::UnknownRule(hit.rule.clone()))?;
                let message = match &hit.detail {
                    Some(detail) => format!("{}: {detail}", rule.message()),
                    None => rule.message().to_owned(),
                };
                let flagged = hit.element.into_iter().collect();
                violations.extend(report(rule, links.get(&hit.rule), flagged, message));
            }
        }
        violations.sort_by(Violation::order);
        violations.dedup();
        Ok(violations)
    }

    /// Reads the `check` prop of every invariant and binding decision record once.
    fn link_rules(&self, model: &Model) -> Result<Linked, Error> {
        let mut linked = Linked::default();
        let mut superseded = BTreeSet::new();
        let records = adrs(&model.nodes, &model.edges);
        for node in model.nodes.values() {
            let source = match (node.kind.as_str(), records.get(&node.id).map(|adr| adr.status)) {
                (INVARIANT_KIND, _) => Source::Invariant(node.id.clone()),
                (ADR_KIND, Some(AdrStatus::Accepted)) => Source::Adr(node.id.clone()),
                (ADR_KIND, Some(AdrStatus::Superseded)) => {
                    if let Some(Ok(Check::Rule(name))) = node.props.get(PROP_CHECK).map(|raw| raw.parse()) {
                        superseded.insert(name);
                    }
                    continue;
                }
                _ => continue,
            };
            let Some(raw) = node.props.get(PROP_CHECK) else {
                continue;
            };
            let problem = match raw.parse::<Check>() {
                Ok(Check::Rule(name)) if self.rules.contains_key(&name) => {
                    let severity = node.props.get(PROP_SEVERITY).and_then(|s| s.parse().ok());
                    linked.links.entry(name).or_default().push(Link { source, severity });
                    continue;
                }
                Ok(Check::Rule(name)) => format!("check names rule {name}, which has no rule file"),
                Ok(Check::Manual | Check::Described(_)) => continue,
                Err(err) => format!("check {raw:?} is not a rule reference: {err}"),
            };
            linked.unresolved.push(Link { source, severity: None }.claim(Violation {
                invariant_id: None,
                adr_id: None,
                rule: RuleName::new(UNKNOWN_RULE_VIOLATION).map_err(Error::InvalidBuiltinName)?,
                severity: RuleSeverity::Must,
                element_refs: vec![Ref::Node(node.id.clone())],
                message: problem,
            }));
        }
        linked.retired = superseded.into_iter().filter(|name| !linked.links.contains_key(name)).collect();
        Ok(linked)
    }
}

/// A clause that names a node the model lacks would silently never match (or always match, in an
/// `unless`), so it is reported instead.
fn unknown_node_violations<'r>(
    rules: impl Iterator<Item = &'r RuleDef>,
    model: &Model,
    links: &BTreeMap<RuleName, Vec<Link>>,
) -> Result<Vec<Violation>, Error> {
    let name = RuleName::new(UNKNOWN_NODE_VIOLATION).map_err(Error::InvalidBuiltinName)?;
    let mut out = Vec::new();
    for rule in rules {
        for problem in rule_problems(rule, model) {
            let stand_in = Violation {
                invariant_id: None,
                adr_id: None,
                rule: name.clone(),
                severity: RuleSeverity::Must,
                element_refs: Vec::new(),
                message: problem,
            };
            out.extend(report_as(links.get(rule.name()), stand_in));
        }
    }
    Ok(out)
}

/// What is wrong with the nodes `rule` names in `model`; a run reports each as `rule-unknown-node`.
pub fn rule_problems(rule: &RuleDef, model: &Model) -> BTreeSet<String> {
    let RuleSpec::EdgeFilter { when, unless } = rule.spec() else {
        return BTreeSet::new();
    };
    when.iter().chain(unless).flat_map(|clause| clause_problems(rule.name(), clause, model)).collect()
}

/// What is wrong with the nodes `clause` names, as messages.
fn clause_problems(rule: &RuleName, clause: &Clause, model: &Model) -> Vec<String> {
    let named = [
        ("src_owner", &clause.src_owner, true),
        ("dst_owner", &clause.dst_owner, true),
        ("src_under", &clause.src_under, false),
        ("dst_under", &clause.dst_under, false),
    ];
    let mut problems = Vec::new();
    for (field, id, must_be_service) in named {
        let Some(id) = id else {
            continue;
        };
        match model.nodes.get(id) {
            None => problems.push(format!("rule {rule}: {field} names node {id}, which is not in the model")),
            Some(node) if must_be_service && node.kind.as_str() != KIND_SERVICE => problems.push(format!(
                "rule {rule}: {field} names node {id}, which has kind {} instead of service",
                node.kind.as_str()
            )),
            Some(_) => {}
        }
    }
    problems
}

/// One violation of `rule` per linking node, or a single unlinked one.
fn report(rule: &RuleDef, links: Option<&Vec<Link>>, flagged: Vec<Ref>, message: String) -> Vec<Violation> {
    let base = Violation {
        invariant_id: None,
        adr_id: None,
        rule: rule.name().clone(),
        severity: rule.severity(),
        element_refs: flagged,
        message,
    };
    match links {
        Some(linked) => linked
            .iter()
            .map(|l| l.claim(Violation { severity: l.severity.unwrap_or(rule.severity()), ..base.clone() }))
            .collect(),
        None => vec![base],
    }
}

/// `stand_in` once per linking node, keeping its own rule name and severity.
fn report_as(links: Option<&Vec<Link>>, stand_in: Violation) -> Vec<Violation> {
    match links {
        Some(linked) => linked.iter().map(|l| l.claim(stand_in.clone())).collect(),
        None => vec![stand_in],
    }
}
