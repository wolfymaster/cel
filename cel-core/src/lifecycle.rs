use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleState {
    Drafting,
    Proposed,
    Approved,
    Implementing,
    InReview,
    Merged,
    Abandoned,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleEvent {
    Propose,
    Reject,
    Approve,
    Start,
    RequestReview,
    ChangesRequested,
    Merge,
    Abandon,
}

/// A fact about the world that a transition depends on. The caller supplies facts, so the core
/// never touches git or the spec store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Guard {
    HasSpec,
    HeadIsAncestorOfMain,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    pub has_spec: bool,
    pub head_is_ancestor_of_main: bool,
}

impl Facts {
    fn holds(&self, guard: Guard) -> bool {
        match guard {
            Guard::HasSpec => self.has_spec,
            Guard::HeadIsAncestorOfMain => self.head_is_ancestor_of_main,
        }
    }
}

impl LifecycleState {
    pub const ALL: [LifecycleState; 7] = [
        LifecycleState::Drafting,
        LifecycleState::Proposed,
        LifecycleState::Approved,
        LifecycleState::Implementing,
        LifecycleState::InReview,
        LifecycleState::Merged,
        LifecycleState::Abandoned,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LifecycleState::Drafting => "drafting",
            LifecycleState::Proposed => "proposed",
            LifecycleState::Approved => "approved",
            LifecycleState::Implementing => "implementing",
            LifecycleState::InReview => "in_review",
            LifecycleState::Merged => "merged",
            LifecycleState::Abandoned => "abandoned",
        }
    }

    /// Terminal states accept no events. A merged layer is archived and an abandoned one needs a
    /// rebase onto main to come back, which is a new layer.
    pub fn is_terminal(self) -> bool {
        matches!(self, LifecycleState::Merged | LifecycleState::Abandoned)
    }

    /// Takes one step, or says why it cannot. Entry actions (archive the layer, reconcile the
    /// base on merge) belong to the caller; the machine only decides the next state.
    pub fn apply(self, event: LifecycleEvent, facts: Facts) -> Result<LifecycleState, Error> {
        let rule = RULES
            .iter()
            .find(|rule| rule.from == self && rule.event == event)
            .ok_or(Error::InvalidTransition { from: self, event })?;
        match rule.guard {
            Some(guard) if !facts.holds(guard) => Err(Error::GuardFailed { from: self, event, guard }),
            _ => Ok(rule.to),
        }
    }

    /// Events accepted right now, in declaration order. The MCP server offers exactly these.
    pub fn valid_events(self, facts: Facts) -> Vec<LifecycleEvent> {
        LifecycleEvent::ALL.into_iter().filter(|event| self.apply(*event, facts).is_ok()).collect()
    }

    /// Every state reachable from here under fixed facts, including this one.
    pub fn reachable(self, facts: Facts) -> BTreeSet<LifecycleState> {
        let mut seen = BTreeSet::from([self]);
        let mut frontier = vec![self];
        while let Some(state) = frontier.pop() {
            for event in state.valid_events(facts) {
                if let Ok(next) = state.apply(event, facts)
                    && seen.insert(next)
                {
                    frontier.push(next);
                }
            }
        }
        seen
    }
}

impl LifecycleEvent {
    pub const ALL: [LifecycleEvent; 8] = [
        LifecycleEvent::Propose,
        LifecycleEvent::Reject,
        LifecycleEvent::Approve,
        LifecycleEvent::Start,
        LifecycleEvent::RequestReview,
        LifecycleEvent::ChangesRequested,
        LifecycleEvent::Merge,
        LifecycleEvent::Abandon,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LifecycleEvent::Propose => "propose",
            LifecycleEvent::Reject => "reject",
            LifecycleEvent::Approve => "approve",
            LifecycleEvent::Start => "start",
            LifecycleEvent::RequestReview => "request_review",
            LifecycleEvent::ChangesRequested => "changes_requested",
            LifecycleEvent::Merge => "merge",
            LifecycleEvent::Abandon => "abandon",
        }
    }
}

impl Guard {
    pub fn as_str(self) -> &'static str {
        match self {
            Guard::HasSpec => "has_spec",
            Guard::HeadIsAncestorOfMain => "head_is_ancestor_of_main",
        }
    }
}

struct Rule {
    from: LifecycleState,
    event: LifecycleEvent,
    to: LifecycleState,
    guard: Option<Guard>,
}

const fn rule(from: LifecycleState, event: LifecycleEvent, to: LifecycleState, guard: Option<Guard>) -> Rule {
    Rule { from, event, to, guard }
}

/// The whole machine as data. Abandon is listed per state instead of as a wildcard, so the table
/// is the single place to read what is allowed.
const RULES: [Rule; 12] = [
    rule(LifecycleState::Drafting, LifecycleEvent::Propose, LifecycleState::Proposed, None),
    rule(LifecycleState::Proposed, LifecycleEvent::Approve, LifecycleState::Approved, Some(Guard::HasSpec)),
    rule(LifecycleState::Proposed, LifecycleEvent::Reject, LifecycleState::Drafting, None),
    rule(LifecycleState::Approved, LifecycleEvent::Start, LifecycleState::Implementing, None),
    rule(LifecycleState::Implementing, LifecycleEvent::RequestReview, LifecycleState::InReview, None),
    rule(LifecycleState::InReview, LifecycleEvent::Merge, LifecycleState::Merged, Some(Guard::HeadIsAncestorOfMain)),
    rule(LifecycleState::InReview, LifecycleEvent::ChangesRequested, LifecycleState::Implementing, None),
    rule(LifecycleState::Drafting, LifecycleEvent::Abandon, LifecycleState::Abandoned, None),
    rule(LifecycleState::Proposed, LifecycleEvent::Abandon, LifecycleState::Abandoned, None),
    rule(LifecycleState::Approved, LifecycleEvent::Abandon, LifecycleState::Abandoned, None),
    rule(LifecycleState::Implementing, LifecycleEvent::Abandon, LifecycleState::Abandoned, None),
    rule(LifecycleState::InReview, LifecycleEvent::Abandon, LifecycleState::Abandoned, None),
];

impl fmt::Display for LifecycleState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Display for LifecycleEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Display for Guard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LifecycleState {
    type Err = Error;

    fn from_str(raw: &str) -> Result<Self, Error> {
        Self::ALL.into_iter().find(|s| s.as_str() == raw).ok_or_else(|| Error::UnknownState(raw.to_owned()))
    }
}

impl FromStr for LifecycleEvent {
    type Err = Error;

    fn from_str(raw: &str) -> Result<Self, Error> {
        Self::ALL.into_iter().find(|e| e.as_str() == raw).ok_or_else(|| Error::UnknownEvent(raw.to_owned()))
    }
}
