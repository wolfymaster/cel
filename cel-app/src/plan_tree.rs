//! Plans nested under plan nodes: the checks and views that need to see more than one plan.
//!
//! Every function works on a snapshot of all plans keyed by name, so a view or a check never
//! reads one plan while another changes underneath it.

use std::collections::{BTreeMap, BTreeSet};

use cel_core::{Plan, PlanNodeId, PlanStatus};

use crate::error::Error;

/// How many levels of child plans a tree shows below its root; deeper ones are left out.
pub const MAX_PLAN_TREE_DEPTH: usize = 8;

pub(crate) type PlanMap = BTreeMap<String, Plan>;

/// The node a plan hangs from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanParent {
    pub plan: String,
    pub node: PlanNodeId,
}

/// A plan with the plans nested under its nodes. `done` and `total` count task nodes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanTree {
    pub name: String,
    pub title: String,
    pub done: usize,
    pub total: usize,
    pub complete: bool,
    pub children: Vec<PlanTreeChild>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanTreeChild {
    pub node_id: PlanNodeId,
    pub plan: PlanTree,
}

pub(crate) fn snapshot(plans: Vec<Plan>) -> PlanMap {
    plans.into_iter().map(|plan| (plan.name.clone(), plan)).collect()
}

/// For every plan that is a child, the node it hangs from.
pub(crate) fn parents(plans: &PlanMap) -> BTreeMap<String, PlanParent> {
    let mut parents = BTreeMap::new();
    for plan in plans.values() {
        for node in &plan.nodes {
            if let Some(child) = &node.child_plan {
                parents.insert(child.clone(), PlanParent { plan: plan.name.clone(), node: node.id.clone() });
            }
        }
    }
    parents
}

/// The plan `name` with its children, `depth` levels down at most. Fails with `UnknownPlan` when
/// there is no plan `name`; a link to a plan that is not here is left out.
pub(crate) fn tree(plans: &PlanMap, name: &str, depth: usize) -> Result<PlanTree, Error> {
    let plan = plans.get(name).ok_or_else(|| Error::UnknownPlan(name.to_owned()))?;
    let (done, total) = plan.progress();
    let mut children = Vec::new();
    if depth > 0 {
        for node in &plan.nodes {
            // A child can be missing while a sync brings the plans in one by one.
            if let Some(child) = node.child_plan.as_ref().filter(|child| plans.contains_key(*child)) {
                children.push(PlanTreeChild { node_id: node.id.clone(), plan: tree(plans, child, depth - 1)? });
            }
        }
    }
    Ok(PlanTree {
        name: plan.name.clone(),
        title: plan.title.clone(),
        done,
        total,
        complete: plan.is_complete(),
        children,
    })
}

/// The release `name` ships with: its own, or the one of the top-level plan above it. The walk is
/// bounded so a hand-edited loop among the files cannot spin it.
pub(crate) fn release_of(plans: &PlanMap, parents: &BTreeMap<String, PlanParent>, name: &str) -> Option<String> {
    let mut at = name;
    for _ in 0..=MAX_PLAN_TREE_DEPTH {
        match parents.get(at) {
            Some(parent) => at = &parent.plan,
            None => return plans.get(at).and_then(|plan| plan.release.clone()),
        }
    }
    None
}

/// Whether `target` is `from` or lies below it. A hand-edited loop among the files ends the walk
/// instead of spinning.
fn reaches(plans: &PlanMap, from: &str, target: &str) -> bool {
    let mut seen = BTreeSet::new();
    let mut stack = vec![from];
    while let Some(name) = stack.pop() {
        if name == target {
            return true;
        }
        if !seen.insert(name) {
            continue;
        }
        if let Some(plan) = plans.get(name) {
            stack.extend(plan.nodes.iter().filter_map(|node| node.child_plan.as_deref()));
        }
    }
    false
}

/// Checks the links of `next`, an edit of `before`, against the other plans in `plans` (which
/// holds `next` in place of `before`). Only links the edit added and nodes it finished are
/// examined: a link that was already there was accepted when it was made.
pub(crate) fn check_links(plans: &PlanMap, before: &Plan, next: &Plan) -> Result<(), Error> {
    for node in &next.nodes {
        let Some(child_name) = &node.child_plan else {
            continue;
        };
        let was = before.node(&node.id);
        let link_added = was.and_then(|was| was.child_plan.as_ref()) != Some(child_name);
        let finished = node.status == PlanStatus::Done && was.is_none_or(|was| was.status != PlanStatus::Done);
        if !link_added && !finished {
            continue;
        }
        let child = plans.get(child_name).ok_or_else(|| Error::UnknownPlan(child_name.clone()))?;
        if link_added {
            let other = plans.values().find(|plan| {
                plan.nodes
                    .iter()
                    .any(|n| n.child_plan.as_ref() == Some(child_name) && !(plan.name == next.name && n.id == node.id))
            });
            if let Some(other) = other {
                return Err(Error::PlanHasParent { plan: child_name.clone(), parent: other.name.clone() });
            }
            if let Some(release) = &child.release {
                return Err(Error::PlanInRelease { plan: child_name.clone(), release: release.clone() });
            }
            if reaches(plans, child_name, &next.name) {
                return Err(Error::PlanCycle { plan: next.name.clone(), child: child_name.clone() });
            }
        }
        if node.status == PlanStatus::Done && !child.is_complete() {
            return Err(Error::ChildPlanIncomplete { node: node.id.clone(), child: child_name.clone() });
        }
    }
    Ok(())
}

/// Every plan whose view an edit of `before` into `next` changes: the plan, its ancestors, and the
/// children the edit linked or unlinked. `plans` holds `next` in place of `before`.
pub(crate) fn affected(plans: &PlanMap, before: &Plan, next: &Plan) -> Vec<String> {
    let mut names = vec![next.name.clone()];
    for node in &next.nodes {
        let was = before.node(&node.id).and_then(|was| was.child_plan.as_ref());
        if was != node.child_plan.as_ref() {
            names.extend(was.cloned());
            names.extend(node.child_plan.clone());
        }
    }
    let parents = parents(plans);
    let mut up = next.name.as_str();
    while let Some(parent) = parents.get(up) {
        if names.contains(&parent.plan) {
            break;
        }
        names.push(parent.plan.clone());
        up = &parent.plan;
    }
    names.sort();
    names.dedup();
    names
}
