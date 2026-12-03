//! A release (or feature): the unit of shipping that groups related plans.
//!
//! Plans name the release they belong to; a release holds what only it can know: the order the
//! plans must finish in (`needs`), the layer that shows the whole release, and when it shipped.
//! Whether a release is ready is derived from its plans ([`ReleaseStatus::derive`]) and never
//! stored, so it cannot disagree with them.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::plan::{MAX_TEXT_CHARS, MAX_TITLE_CHARS, validate_plan_name};

/// A release orders at most this many plan pairs, so its file stays small.
pub const MAX_RELEASE_NEEDS: usize = 500;

/// `plan` cannot be finished before `needs` is: shown as an arrow from `needs` to `plan`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReleaseNeed {
    pub plan: String,
    pub needs: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Release {
    /// Names the release the way plan names do: `[A-Za-z0-9._-]`, one file per release.
    pub name: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// The layer that models the whole release, if there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<ReleaseNeed>,
    /// Unix milliseconds of the sign-off that shipped it, from the app's clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shipped_at: Option<u64>,
}

/// One edit of a release. A batch of these goes through [`Release::apply`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ReleaseOp {
    SetTitle {
        title: String,
    },
    SetDescription {
        description: String,
    },
    /// Names the layer that shows the release, or clears it with `null`.
    SetLayer {
        layer: Option<String>,
    },
    /// `plan` must finish after `needs`. Both must be plans of the release (the app checks).
    AddNeed {
        plan: String,
        needs: String,
    },
    RemoveNeed {
        plan: String,
        needs: String,
    },
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ReleaseError {
    #[error(transparent)]
    Name(#[from] crate::plan::PlanError),
    #[error("{field} is longer than {limit} characters or has a control character")]
    Text { field: &'static str, limit: usize },
    #[error("plan {0} cannot need itself")]
    SelfNeed(String),
    #[error("{plan} already needs {needs}")]
    DuplicateNeed { plan: String, needs: String },
    #[error("{plan} does not need {needs}")]
    UnknownNeed { plan: String, needs: String },
    #[error("the needs of a release must not loop")]
    NeedCycle,
    #[error("a release orders at most {0} plan pairs")]
    TooManyNeeds(usize),
    #[error("the release has shipped and can no longer change")]
    Shipped,
}

fn check_text(field: &'static str, text: &str, limit: usize, multiline: bool) -> Result<(), ReleaseError> {
    let bad = |c: char| c.is_control() && !(multiline && matches!(c, '\n' | '\t'));
    if text.chars().count() > limit || text.chars().any(bad) {
        return Err(ReleaseError::Text { field, limit });
    }
    Ok(())
}

impl Release {
    pub fn new(name: &str, title: &str) -> Result<Self, ReleaseError> {
        let release = Self {
            name: name.to_owned(),
            title: title.to_owned(),
            description: String::new(),
            layer: None,
            needs: Vec::new(),
            shipped_at: None,
        };
        release.validate()?;
        Ok(release)
    }

    /// Applies `ops` in order to a copy and validates the result; a shipped release refuses every
    /// edit.
    pub fn apply(&self, ops: &[ReleaseOp]) -> Result<Release, ReleaseError> {
        if self.shipped_at.is_some() {
            return Err(ReleaseError::Shipped);
        }
        let mut next = self.clone();
        for op in ops {
            match op {
                ReleaseOp::SetTitle { title } => next.title.clone_from(title),
                ReleaseOp::SetDescription { description } => next.description.clone_from(description),
                ReleaseOp::SetLayer { layer } => next.layer.clone_from(layer),
                ReleaseOp::AddNeed { plan, needs } => {
                    let need = ReleaseNeed { plan: plan.clone(), needs: needs.clone() };
                    if next.needs.contains(&need) {
                        return Err(ReleaseError::DuplicateNeed { plan: need.plan, needs: need.needs });
                    }
                    next.needs.push(need);
                }
                ReleaseOp::RemoveNeed { plan, needs } => {
                    let before = next.needs.len();
                    next.needs.retain(|n| !(&n.plan == plan && &n.needs == needs));
                    if next.needs.len() == before {
                        return Err(ReleaseError::UnknownNeed { plan: plan.clone(), needs: needs.clone() });
                    }
                }
            }
        }
        next.validate()?;
        Ok(next)
    }

    /// The release signed off at `at` (unix milliseconds). Whether it is ready is the app's call.
    pub fn ship(&self, at: u64) -> Result<Release, ReleaseError> {
        if self.shipped_at.is_some() {
            return Err(ReleaseError::Shipped);
        }
        Ok(Release { shipped_at: Some(at), ..self.clone() })
    }

    pub fn validate(&self) -> Result<(), ReleaseError> {
        validate_plan_name(&self.name)?;
        check_text("release title", &self.title, MAX_TITLE_CHARS, false)?;
        check_text("release description", &self.description, MAX_TEXT_CHARS, true)?;
        if let Some(layer) = &self.layer {
            check_text("release layer", layer, MAX_TITLE_CHARS, false)?;
        }
        if self.needs.len() > MAX_RELEASE_NEEDS {
            return Err(ReleaseError::TooManyNeeds(MAX_RELEASE_NEEDS));
        }
        for need in &self.needs {
            validate_plan_name(&need.plan)?;
            validate_plan_name(&need.needs)?;
            if need.plan == need.needs {
                return Err(ReleaseError::SelfNeed(need.plan.clone()));
            }
        }
        self.check_acyclic()
    }

    /// Kahn's algorithm over the needs: whatever cannot be peeled off sits on a loop.
    fn check_acyclic(&self) -> Result<(), ReleaseError> {
        let mut waiting: BTreeMap<&str, usize> = BTreeMap::new();
        let mut unblocks: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for need in &self.needs {
            *waiting.entry(need.plan.as_str()).or_default() += 1;
            waiting.entry(need.needs.as_str()).or_default();
            unblocks.entry(need.needs.as_str()).or_default().push(need.plan.as_str());
        }
        let mut ready: Vec<&str> = waiting.iter().filter(|(_, n)| **n == 0).map(|(p, _)| *p).collect();
        let mut peeled = 0;
        while let Some(plan) = ready.pop() {
            peeled += 1;
            for next in unblocks.get(plan).into_iter().flatten() {
                let count = waiting.get_mut(next).expect("every plan in a need has a count");
                *count -= 1;
                if *count == 0 {
                    ready.push(next);
                }
            }
        }
        if peeled == waiting.len() { Ok(()) } else { Err(ReleaseError::NeedCycle) }
    }

    /// The plans that must finish before `plan`, in release order.
    pub fn needed_by<'a>(&'a self, plan: &'a str) -> impl Iterator<Item = &'a str> {
        self.needs.iter().filter(move |n| n.plan == plan).map(|n| n.needs.as_str())
    }

    /// Every plan name the needs mention.
    pub fn ordered_plans(&self) -> BTreeSet<&str> {
        self.needs.iter().flat_map(|n| [n.plan.as_str(), n.needs.as_str()]).collect()
    }
}

/// Where a release stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseStatus {
    /// Nothing started.
    Planned,
    InProgress,
    /// Every plan is complete and nothing is blocked: a person may ship it.
    Ready,
    Shipped,
}

impl fmt::Display for ReleaseStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Planned => "planned",
            Self::InProgress => "in_progress",
            Self::Ready => "ready",
            Self::Shipped => "shipped",
        })
    }
}

/// What a release needs to know about one of its plans to work out its status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlanFacts {
    /// Some node has left `proposed`.
    pub started: bool,
    pub complete: bool,
    pub blocked: bool,
}

impl ReleaseStatus {
    /// `plans` are the release's top-level plans (a plan nested under another counts through it).
    pub fn derive(shipped: bool, plans: &[PlanFacts]) -> Self {
        if shipped {
            Self::Shipped
        } else if !plans.is_empty() && plans.iter().all(|p| p.complete && !p.blocked) {
            Self::Ready
        } else if plans.iter().any(|p| p.started || p.complete) {
            Self::InProgress
        } else {
            Self::Planned
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn need(plan: &str, needs: &str) -> ReleaseOp {
        ReleaseOp::AddNeed { plan: plan.to_owned(), needs: needs.to_owned() }
    }

    fn release() -> Release {
        Release::new("r1", "Release one").expect("release")
    }

    #[test]
    fn test_new_validates_the_name_and_texts() {
        assert!(Release::new("../x", "t").is_err());
        assert!(Release::new("ok", "bell\u{7}").is_err());
        assert!(Release::new("ok", &"x".repeat(MAX_TITLE_CHARS + 1)).is_err());
    }

    #[test]
    fn test_needs_refuse_self_duplicates_and_loops() {
        let r = release().apply(&[need("b", "a"), need("c", "b")]).expect("chain");
        assert_eq!(r.needed_by("c").collect::<Vec<_>>(), ["b"]);
        assert!(matches!(r.apply(&[need("a", "a")]), Err(ReleaseError::SelfNeed(_))));
        assert!(matches!(r.apply(&[need("c", "b")]), Err(ReleaseError::DuplicateNeed { .. })));
        assert!(matches!(r.apply(&[need("a", "c")]), Err(ReleaseError::NeedCycle)));
        assert!(matches!(
            r.apply(&[ReleaseOp::RemoveNeed { plan: "a".into(), needs: "b".into() }]),
            Err(ReleaseError::UnknownNeed { .. })
        ));
        let cleared = r.apply(&[ReleaseOp::RemoveNeed { plan: "c".into(), needs: "b".into() }]).expect("remove");
        assert_eq!(cleared.needs.len(), 1);
    }

    #[test]
    fn test_a_shipped_release_refuses_edits_and_a_second_shipping() {
        let shipped = release().ship(5).expect("ship");
        assert_eq!(shipped.shipped_at, Some(5));
        assert_eq!(shipped.apply(&[ReleaseOp::SetTitle { title: "x".into() }]), Err(ReleaseError::Shipped));
        assert_eq!(shipped.ship(6), Err(ReleaseError::Shipped));
    }

    #[test]
    fn test_status_is_derived_from_the_plans() {
        let facts = |started, complete, blocked| PlanFacts { started, complete, blocked };
        let cases = [
            (false, vec![], ReleaseStatus::Planned),
            (false, vec![facts(false, false, false)], ReleaseStatus::Planned),
            (false, vec![facts(true, false, false), facts(false, false, false)], ReleaseStatus::InProgress),
            (false, vec![facts(true, true, false), facts(false, false, false)], ReleaseStatus::InProgress),
            (false, vec![facts(true, true, false), facts(true, true, false)], ReleaseStatus::Ready),
            (false, vec![facts(true, true, true)], ReleaseStatus::InProgress),
            (true, vec![facts(true, true, false)], ReleaseStatus::Shipped),
        ];
        for (shipped, plans, want) in cases {
            assert_eq!(ReleaseStatus::derive(shipped, &plans), want, "{plans:?}");
        }
    }
}
