use std::collections::{BTreeMap, BTreeSet};

use cel_core::{
    Check, Clause, Conventions, EngineId, INVARIANT_KIND, Id, Model, PROP_CHECK, PROP_SEVERITY, Ref, RuleDef, RuleName,
    RuleSeverity, RuleSpec, UNKNOWN_NODE_VIOLATION, UNKNOWN_RULE_VIOLATION,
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
    invariant: Id,
    severity: Option<RuleSeverity>,
}

/// Invariants that reference each rule, and the violations of references that do not resolve.
type Linked = (BTreeMap<RuleName, Vec<Link>>, Vec<Violation>);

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
        let (links, mut violations) = self.link_invariants(model)?;
        violations.extend(self.unknown_node_violations(model, &links)?);
        let mut by_engine: BTreeMap<&EngineId, Vec<&RuleDef>> = BTreeMap::new();
        for rule in self.rules.values().filter(|r| self.selection.as_ref().is_none_or(|s| s.contains(r.name()))) {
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

    /// Reads every invariant's `check` prop once. Returns the links by rule name, and a violation
    /// for each link that cannot resolve.
    fn link_invariants(&self, model: &Model) -> Result<Linked, Error> {
        let mut links: BTreeMap<RuleName, Vec<Link>> = BTreeMap::new();
        let mut unresolved = Vec::new();
        for node in model.nodes.values().filter(|n| n.kind.as_str() == INVARIANT_KIND) {
            let Some(raw) = node.props.get(PROP_CHECK) else {
                continue;
            };
            let problem = match raw.parse::<Check>() {
                Ok(Check::Rule(name)) if self.rules.contains_key(&name) => {
                    let severity = node.props.get(PROP_SEVERITY).and_then(|s| s.parse().ok());
                    links.entry(name).or_default().push(Link { invariant: node.id.clone(), severity });
                    continue;
                }
                Ok(Check::Rule(name)) => format!("check names rule {name}, which has no rule file"),
                Ok(Check::Manual | Check::Described(_)) => continue,
                Err(err) => format!("check {raw:?} is not a rule reference: {err}"),
            };
            unresolved.push(Violation {
                invariant_id: Some(node.id.clone()),
                rule: RuleName::new(UNKNOWN_RULE_VIOLATION).map_err(Error::InvalidBuiltinName)?,
                severity: RuleSeverity::Must,
                element_refs: vec![Ref::Node(node.id.clone())],
                message: problem,
            });
        }
        Ok((links, unresolved))
    }

    /// A clause that names a node the model lacks would silently never match (or always match, in
    /// an `unless`), so it is reported instead.
    fn unknown_node_violations(
        &self,
        model: &Model,
        links: &BTreeMap<RuleName, Vec<Link>>,
    ) -> Result<Vec<Violation>, Error> {
        let name = RuleName::new(UNKNOWN_NODE_VIOLATION).map_err(Error::InvalidBuiltinName)?;
        let mut out = Vec::new();
        for rule in self.rules.values() {
            let RuleSpec::EdgeFilter { when, unless } = rule.spec() else {
                continue;
            };
            let problems: BTreeSet<String> =
                when.iter().chain(unless).flat_map(|clause| clause_problems(rule.name(), clause, model)).collect();
            for problem in problems {
                let stand_in = Violation {
                    invariant_id: None,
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

/// One violation of `rule` per linking invariant, or a single unlinked one.
fn report(rule: &RuleDef, links: Option<&Vec<Link>>, flagged: Vec<Ref>, message: String) -> Vec<Violation> {
    let base = Violation {
        invariant_id: None,
        rule: rule.name().clone(),
        severity: rule.severity(),
        element_refs: flagged,
        message,
    };
    match links {
        Some(linked) => linked
            .iter()
            .map(|l| Violation {
                invariant_id: Some(l.invariant.clone()),
                severity: l.severity.unwrap_or(rule.severity()),
                ..base.clone()
            })
            .collect(),
        None => vec![base],
    }
}

/// `stand_in` once per linking invariant, keeping its own rule name and severity.
fn report_as(links: Option<&Vec<Link>>, stand_in: Violation) -> Vec<Violation> {
    match links {
        Some(linked) => {
            linked.iter().map(|l| Violation { invariant_id: Some(l.invariant.clone()), ..stand_in.clone() }).collect()
        }
        None => vec![stand_in],
    }
}
