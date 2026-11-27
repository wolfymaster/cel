use std::collections::BTreeSet;

use canvas_core::{Layer, Merged, Model, merge};

use crate::error::Error;
use crate::ruleset::RuleSet;
use crate::violation::Violation;

/// A merge together with the rule violations it introduces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckedMerge {
    pub merged: Merged,
    /// Violations of the merged model that the base model does not have, matched on rule and
    /// flagged elements only. A violation already in the base is not new, even when a layer
    /// changed which invariant reports it, its severity or its wording. A violation that flags no
    /// element (an unresolved reference) is matched on its message as well.
    pub new_violations: Vec<Violation>,
}

/// `canvas_core::merge`, then the rules over the result. Layers can each be clean and still merge
/// into a model that breaks a rule, because a rule can read elements one layer changed and
/// another layer did not touch (an edge and the node it hangs from, or two reparentings that only
/// together lift a node out of its service). Errors are those of `RuleSet::run`.
pub fn merge_checked(base: &Model, layers: &[Layer], rules: &RuleSet<'_>) -> Result<CheckedMerge, Error> {
    merge_checked_against(base, layers, rules, &rules.run(base)?)
}

/// `merge_checked` with the base's violations already in hand (`rules.run(base)`), for callers that
/// check many merges over one base and would otherwise rerun the base for each.
pub fn merge_checked_against(
    base: &Model,
    layers: &[Layer],
    rules: &RuleSet<'_>,
    base_violations: &[Violation],
) -> Result<CheckedMerge, Error> {
    let merged = merge(base, layers);
    let known: BTreeSet<_> = base_violations.iter().map(Violation::key).collect();
    let new_violations = rules.run(&merged.model)?.into_iter().filter(|v| !known.contains(&v.key())).collect();
    Ok(CheckedMerge { merged, new_violations })
}
