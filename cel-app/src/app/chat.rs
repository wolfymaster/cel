//! The agent's side of the plan chats: what the person wrote that it has not confirmed reading.
//!
//! Reading and confirming are separate steps. A reply handed to an agent that is no longer
//! listening stays unread, so it is delivered again instead of being lost.

use std::collections::{BTreeMap, BTreeSet};

use cel_core::{Clock, Entropy, PlanMessage};
use serde::{Deserialize, Serialize};

use super::App;
use crate::error::Error;
use crate::plan_tree::PlanTree;

/// Which plans' chats to look at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatScope {
    All,
    /// A plan and every plan nested under it.
    Plan(String),
    /// Every plan that ships with a release.
    Release(String),
}

/// A line the person wrote, with the plan whose chat it is in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxMessage {
    pub plan: String,
    #[serde(flatten)]
    pub message: PlanMessage,
}

/// The unread lines of the plans in a scope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatInbox {
    /// By plan name, then oldest first.
    pub messages: Vec<InboxMessage>,
    /// Whether every plan in the scope is complete, so no answer is needed any more.
    pub complete: bool,
}

impl ChatInbox {
    /// The newest message id per plan: what `confirm_plan_messages` takes once these were read.
    pub fn confirmation(&self) -> BTreeMap<String, u64> {
        self.messages.iter().map(|line| (line.plan.clone(), line.message.id)).collect()
    }
}

fn collect_names(tree: &PlanTree, names: &mut BTreeSet<String>) {
    names.insert(tree.name.clone());
    for child in &tree.children {
        collect_names(&child.plan, names);
    }
}

impl<C: Clock + Clone, E: Entropy> App<C, E> {
    /// What the person wrote in the chats of `scope` that the agent has not confirmed reading.
    /// Changes nothing. Fails with `UnknownPlan` or `UnknownRelease` for a scope that is gone.
    pub fn plan_inbox(&self, scope: &ChatScope) -> Result<ChatInbox, Error> {
        let names: Option<BTreeSet<String>> = match scope {
            ChatScope::All => None,
            ChatScope::Plan(name) => {
                let mut names = BTreeSet::new();
                collect_names(&self.plan_tree(name)?, &mut names);
                Some(names)
            }
            ChatScope::Release(name) => Some(self.get_release(name)?.plans.into_iter().map(|plan| plan.name).collect()),
        };
        let mut inbox = ChatInbox { messages: Vec::new(), complete: true };
        for (name, plan) in self.plan_snapshot()? {
            if names.as_ref().is_some_and(|names| !names.contains(&name)) {
                continue;
            }
            inbox.complete &= plan.is_complete();
            let unread = plan.unread_for_agent().into_iter().cloned();
            inbox.messages.extend(unread.map(|message| InboxMessage { plan: name.clone(), message }));
        }
        Ok(inbox)
    }

    /// Counts each named plan's messages up to the given id as read by the agent. Doing it twice
    /// changes nothing. Fails with `UnknownPlan`.
    pub fn confirm_plan_messages(&self, up_to: &BTreeMap<String, u64>) -> Result<(), Error> {
        for (name, id) in up_to {
            let before = self.get_plan(name)?.agent_read;
            if self.plans.modify(name, |plan| Ok(plan.read_by_agent(*id)))?.agent_read != before {
                self.emit_plan(name);
            }
        }
        Ok(())
    }
}
