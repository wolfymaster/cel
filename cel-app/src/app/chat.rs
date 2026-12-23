//! The agent's side of the plan chats: what the person wrote that it has not confirmed reading.
//!
//! Reading and confirming are separate steps. A reply handed to an agent that is no longer
//! listening stays unread, so it is delivered again instead of being lost.
//!
//! Every message comes with its context, so an agent that has forgotten the conversation, or follows
//! several at once, can tell what each line is about.

use std::collections::{BTreeMap, BTreeSet};

use std::sync::PoisonError;

use cel_core::{Clock, Entropy, Plan, PlanMessage, PlanNode};
use serde::{Deserialize, Serialize};

use super::App;
use crate::error::Error;
use crate::plan_tree::{self, PlanMap, PlanTree};

use super::references::Target;

/// How many lines before a message that begins a conversation come with it.
const RECENT_LINES: usize = 3;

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
    #[serde(default)]
    pub context: MessageContext,
}

/// What a message is about, as things stand when the agent reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageContext {
    pub plan_title: String,
    /// The release the plan ships with, through its parent when it is nested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    /// The step the message is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<PlanNode>,
    /// The conversation the message continues, oldest first, without the message itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thread: Vec<PlanMessage>,
    /// For a message that continues no conversation: the lines written just before it, which may
    /// be about other things.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent: Vec<PlanMessage>,
    /// What the references in the message and its conversation lead to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<Target>,
}

/// When an agent last looked at a plan's chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentPresence {
    /// Unix milliseconds.
    pub heard_at: u64,
    /// It is waiting for a message right now.
    pub waiting: bool,
}

/// The unread lines of the plans in a scope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatInbox {
    /// By plan name, then oldest first.
    pub messages: Vec<InboxMessage>,
    /// Whether every plan in the scope is complete, so no answer is needed any more.
    pub complete: bool,
}

/// How often a chat that is only being read, not waited on, announces it.
const PRESENCE_REFRESH_MILLIS: u64 = 30_000;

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
    /// The names of the plans in `scope`; `None` for all of them.
    fn scope_names(&self, scope: &ChatScope) -> Result<Option<BTreeSet<String>>, Error> {
        Ok(match scope {
            ChatScope::All => None,
            ChatScope::Plan(name) => {
                let mut names = BTreeSet::new();
                collect_names(&self.plan_tree(name)?, &mut names);
                Some(names)
            }
            ChatScope::Release(name) => Some(self.get_release(name)?.plans.into_iter().map(|plan| plan.name).collect()),
        })
    }

    /// What the person wrote in the chats of `scope` that the agent has not confirmed reading.
    /// Changes nothing. Fails with `UnknownPlan` or `UnknownRelease` for a scope that is gone.
    pub fn plan_inbox(&self, scope: &ChatScope) -> Result<ChatInbox, Error> {
        let names = self.scope_names(scope)?;
        let plans = self.plan_snapshot()?;
        let mut inbox = ChatInbox { messages: Vec::new(), complete: true };
        for (name, plan) in &plans {
            if names.as_ref().is_some_and(|names| !names.contains(name)) {
                continue;
            }
            inbox.complete &= plan.is_complete();
            inbox.messages.extend(self.unread_with_context(&plans, plan)?);
        }
        Ok(inbox)
    }

    /// The unread lines of the chat of `name` alone. Fails with `UnknownPlan`.
    pub fn unread_plan_messages(&self, name: &str) -> Result<Vec<InboxMessage>, Error> {
        let plans = self.plan_snapshot()?;
        let plan = plans.get(name).ok_or_else(|| Error::UnknownPlan(name.to_owned()))?;
        self.unread_with_context(&plans, plan)
    }

    fn unread_with_context(&self, plans: &PlanMap, plan: &Plan) -> Result<Vec<InboxMessage>, Error> {
        let unread = plan.unread_for_agent();
        if unread.is_empty() {
            return Ok(Vec::new());
        }
        let release = plan_tree::release_of(plans, &plan_tree::parents(plans), &plan.name);
        unread
            .into_iter()
            .map(|message| {
                let thread: Vec<PlanMessage> = plan.thread_before(message).into_iter().cloned().collect();
                let recent = if thread.is_empty() {
                    let before: Vec<&PlanMessage> = plan.messages.iter().filter(|m| m.id < message.id).collect();
                    before[before.len().saturating_sub(RECENT_LINES)..].iter().map(|m| (*m).clone()).collect()
                } else {
                    Vec::new()
                };
                let said = thread.iter().chain([message]).map(|m| m.text.as_str());
                let references = self.resolve(plans, &plan.name, said)?.into_targets();
                let context = MessageContext {
                    plan_title: plan.title.clone(),
                    release: release.clone(),
                    step: message.node.as_ref().and_then(|node| plan.node(node)).cloned(),
                    thread,
                    recent,
                    references,
                };
                Ok(InboxMessage { plan: plan.name.clone(), message: message.clone(), context })
            })
            .collect()
    }

    /// Notes that an agent is looking at the chats of `scope`, and whether it now waits there for a
    /// message, so the people watching can tell. Fails like `plan_inbox`.
    pub fn agent_looked(&self, scope: &ChatScope, waiting: bool) -> Result<(), Error> {
        let names = match self.scope_names(scope)? {
            Some(names) => names,
            None => self.plan_snapshot()?.into_keys().collect(),
        };
        let now = AgentPresence { heard_at: self.clock.now_millis(), waiting };
        let mut changed = Vec::new();
        {
            let mut agents = self.agents.lock().unwrap_or_else(PoisonError::into_inner);
            for name in names {
                if agents.get(&name).is_none_or(|b| {
                    b.waiting != waiting || now.heard_at.saturating_sub(b.heard_at) >= PRESENCE_REFRESH_MILLIS
                }) {
                    agents.insert(name.clone(), now);
                    changed.push(name);
                }
            }
        }
        self.emit_plans(&changed);
        Ok(())
    }

    /// When an agent last looked at the chat of `plan` since this app started.
    pub fn agent_presence(&self, plan: &str) -> Option<AgentPresence> {
        self.agents.lock().unwrap_or_else(PoisonError::into_inner).get(plan).copied()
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
