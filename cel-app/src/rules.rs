//! The architecture rules of the base: listing them with what they flag, trying one out, and
//! saving one to the stored model. A rule belongs to the base, never to a layer.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::PoisonError;

use cel_core::{Cel, Check, Clock, EngineId, Entropy, Id, NewRule, PROP_CHECK, RuleDef, RuleName};
use cel_rules::{RuleSet, Violation, check_globs, engine_for, rule_problems};
use serde::Serialize;

use crate::app::{App, BaseState};
use crate::error::Error;

/// A rule with how it stands in the base model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RuleView {
    pub rule: RuleDef,
    /// Whether the rule reads source files, which only `cel check --rules` does: `violations` is
    /// empty then because nothing was checked, not because nothing is wrong.
    pub needs_source: bool,
    /// The invariants and decision records whose `check` names the rule.
    pub linked_from: Vec<Id>,
    /// Nodes the rule names that the model lacks, or that are not what the rule takes them for. It
    /// cannot be trusted while there are any.
    pub problems: BTreeSet<String>,
    /// What the rule flags in the base model, once per linked node.
    pub violations: Vec<Violation>,
}

/// Which engine reads the spec is not the author's to choose, so it is not part of `NewRule`.
fn define(new: NewRule) -> Result<RuleDef, Error> {
    let NewRule { name, severity, message, spec, codebase } = new;
    let engine = EngineId::new(engine_for(&spec))?;
    let rule = RuleDef::new(name, engine, severity, message, spec)?.with_codebase(codebase)?;
    check_globs(&rule)?;
    Ok(rule)
}

impl<C: Clock + Clone, E: Entropy> App<C, E> {
    /// Every rule of the base by name.
    pub fn rules(&self) -> Result<Vec<RuleView>, Error> {
        self.rule_views(&self.base_state(), &[])
    }

    /// One rule of the base. Fails with `Rules(UnknownRule)`.
    pub fn rule(&self, name: &RuleName) -> Result<RuleView, Error> {
        self.rule_view(&self.base_state(), name)
    }

    /// What the base would look like with `new` among its rules, instead of the one of that name if
    /// there is one. Changes nothing. Fails with `Core` or `Rules(BadGlob)` for a rule that means
    /// nothing, and with `UnknownCodebase` for a codebase the project does not list.
    pub fn preview_rule(&self, new: NewRule) -> Result<RuleView, Error> {
        let rule = define(new)?;
        self.check_codebase_names(rule.codebase().into_iter().map(Some))?;
        let name = rule.name().clone();
        let mut state = self.base_state();
        state.rules.insert(name.clone(), rule);
        self.rule_view(&state, &name)
    }

    /// Writes `new` to the stored model, over the rule of that name if there is one, and shows it at
    /// once. A rule that flags something is saved all the same. Fails like `preview_rule`, with
    /// `ModelNotOwned` when the model is not this app's to change, and with `StaleModel` when
    /// somebody else wrote the model meanwhile; nothing is changed then.
    pub fn save_rule(&self, new: NewRule) -> Result<RuleView, Error> {
        let view = self.preview_rule(new)?;
        let base = self.stored_base.as_ref().ok_or(Error::ModelNotOwned)?;
        let cel = base.update(|cel| {
            let mut next = cel.clone();
            next.rules.insert(view.rule.name().clone(), view.rule.clone());
            Ok(next)
        })?;
        self.show_stored(cel)?;
        Ok(view)
    }

    /// Whether this app may change the stored model.
    pub fn owns_model(&self) -> bool {
        self.stored_base.is_some()
    }

    /// Makes what was just stored the base, without the guide, as the watcher loads it, so its next
    /// refresh finds the same one.
    pub(crate) fn show_stored(&self, cel: Cel) -> Result<(), Error> {
        self.set_base_cel(Cel { guide: None, ..cel })
    }

    fn base_state(&self) -> BaseState {
        self.base.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn rule_view(&self, state: &BaseState, name: &RuleName) -> Result<RuleView, Error> {
        let views = self.rule_views(state, std::slice::from_ref(name))?;
        views.into_iter().next().ok_or_else(|| cel_rules::Error::UnknownRule(name.clone()).into())
    }

    /// The rules named in `selection`, or all of them when it is empty.
    fn rule_views(&self, state: &BaseState, selection: &[RuleName]) -> Result<Vec<RuleView>, Error> {
        let mut set = RuleSet::new(&state.rules, &state.conventions, &self.engines);
        if !selection.is_empty() {
            set = set.select(selection)?;
        }
        let mut flagged: BTreeMap<RuleName, Vec<Violation>> = BTreeMap::new();
        for violation in set.run(&state.model)? {
            flagged.entry(violation.rule.clone()).or_default().push(violation);
        }
        let mut linked: BTreeMap<RuleName, Vec<Id>> = BTreeMap::new();
        for node in state.model.nodes.values() {
            if let Some(Ok(Check::Rule(name))) = node.props.get(PROP_CHECK).map(|raw| raw.parse()) {
                linked.entry(name).or_default().push(node.id.clone());
            }
        }
        let chosen = state.rules.values().filter(|rule| selection.is_empty() || selection.contains(rule.name()));
        Ok(chosen
            .map(|rule| RuleView {
                rule: rule.clone(),
                needs_source: rule.reads_source(),
                linked_from: linked.remove(rule.name()).unwrap_or_default(),
                problems: rule_problems(rule, &state.model),
                violations: flagged.remove(rule.name()).unwrap_or_default(),
            })
            .collect())
    }
}
