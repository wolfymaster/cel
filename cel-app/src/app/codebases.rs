//! Listing one more codebase in a project whose stored model the app may change.

use cel_core::{Clock, Codebase, Entropy, Plan, add_codebase, name_codebase};

use super::App;
use crate::error::Error;
use crate::store::LayerRecord;

/// `record` with `codebase` named wherever it says none, for a project whose only codebase that was.
pub fn layer_naming_codebase(record: &LayerRecord, codebase: &str) -> LayerRecord {
    let mut named = record.clone();
    for element in named.changes.values_mut().filter_map(|change| change.after.as_mut()) {
        name_codebase(element, codebase);
    }
    for branch in named.branches.iter_mut().filter(|branch| branch.codebase.is_empty()) {
        codebase.clone_into(&mut branch.codebase);
    }
    named
}

/// `plan` with `codebase` named in every reference that says none.
pub fn plan_naming_codebase(plan: &Plan, codebase: &str) -> Plan {
    let mut named = plan.clone();
    for reference in named.nodes.iter_mut().flat_map(|node| &mut node.refs) {
        reference.codebase.get_or_insert_with(|| codebase.to_owned());
    }
    named
}

impl<C: Clock + Clone, E: Entropy> App<C, E> {
    /// Lists `added` in the model of every branch the store holds; `false` when it is listed already.
    /// A second codebase makes references that name none ambiguous, so the models, layers and plans
    /// then name the first one: the listed one, else the project's own repository, called `current`
    /// or else as the project is.
    ///
    /// The default branch's model is written last. Until then the project still has the codebases it
    /// had, so a call that failed half way can be repeated.
    ///
    /// Fails with `ModelNotOwned` when the model is not this app's to change, with `InvalidCodebase`
    /// and `StoreInCodebase` before anything is written, and with `StaleVersion` or `StaleModel` when
    /// somebody else wrote meanwhile.
    pub fn add_codebase(&self, added: &Codebase, current: Option<&str>) -> Result<bool, Error> {
        let base = self.stored_base.as_ref().ok_or(Error::ModelNotOwned)?;
        let listed = self.codebases();
        if listed.contains(added) {
            return Ok(false);
        }
        let first = match listed.first() {
            Some(first) => first.clone(),
            // A project without a repository has no code its references could mean but the new one's.
            None => base.own_codebase(current)?.unwrap_or_else(|| added.clone()),
        };
        let add = |cel: &cel_core::Cel| {
            let mut cel = cel.clone();
            add_codebase(&mut cel, &first, added)?;
            Ok(cel)
        };
        base.check(add)?;
        if listed.len() <= 1 {
            for record in self.store.list()?.records {
                let named = layer_naming_codebase(&record, &first.name);
                if named != record {
                    self.store.put(named)?;
                }
            }
            for plan in self.plans.list()? {
                if plan_naming_codebase(&plan, &first.name) != plan {
                    self.plans.modify(&plan.name, |plan| Ok(plan_naming_codebase(plan, &first.name)))?;
                }
            }
        }
        base.update_other_branches(add)?;
        self.show_stored(base.update(add)?)?;
        Ok(true)
    }
}
