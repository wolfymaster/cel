//! The release side of [`App`]: releases group top-level plans, and a release's status is
//! derived from the plans that ship with it.

use cel_core::{Plan, PlanFacts, PlanOp, PlanStatus, Release, ReleaseOp, ReleaseStatus};

use super::{App, PlanSummary};
use crate::error::Error;
use crate::plan_tree;
use crate::store::validate_layer_name;
use cel_core::{Clock, Entropy};

/// A release with where it stands and the plans that ship with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseView {
    pub release: Release,
    pub status: ReleaseStatus,
    /// Every plan of the release, nested ones included (each knows its `parent`), ordered by name.
    pub plans: Vec<PlanSummary>,
    /// Task nodes done and in total across `plans`.
    pub done: usize,
    pub total: usize,
}

impl<C: Clock + Clone, E: Entropy> App<C, E> {
    pub(super) fn emit_release(&self, name: &str) {
        // Sending fails only when nobody is subscribed, which is a normal state.
        let _ = self.events.send(crate::event::AppEvent {
            layer: None,
            version: None,
            change: crate::event::AppChange::ReleaseChanged { name: name.to_owned() },
        });
    }

    fn release_view(&self, release: Release, plans: &[Plan], summaries: &[PlanSummary]) -> ReleaseView {
        let members: Vec<PlanSummary> =
            summaries.iter().filter(|s| s.release.as_deref() == Some(release.name.as_str())).cloned().collect();
        let facts: Vec<PlanFacts> = members
            .iter()
            .filter(|s| s.parent.is_none())
            .filter_map(|s| plans.iter().find(|p| p.name == s.name))
            .map(|plan| facts_of(plan, summaries, plans))
            .collect();
        let status = ReleaseStatus::derive(release.shipped_at.is_some(), &facts);
        let (done, total) = members.iter().fold((0, 0), |(d, t), s| (d + s.done, t + s.total));
        ReleaseView { release, status, plans: members, done, total }
    }

    /// Every release with its status and plans, ordered by name.
    pub fn list_releases(&self) -> Result<Vec<ReleaseView>, Error> {
        let (plans, summaries) = (self.plan_snapshot()?.into_values().collect::<Vec<_>>(), self.list_plans()?);
        Ok(self.plans.list_releases()?.into_iter().map(|r| self.release_view(r, &plans, &summaries)).collect())
    }

    /// Fails with `UnknownRelease`.
    pub fn get_release(&self, name: &str) -> Result<ReleaseView, Error> {
        let release = self.plans.get_release(name)?.ok_or_else(|| Error::UnknownRelease(name.to_owned()))?;
        let plans: Vec<Plan> = self.plan_snapshot()?.into_values().collect();
        Ok(self.release_view(release, &plans, &self.list_plans()?))
    }

    /// A new, empty release. Fails with `ReleaseExists` or `InvalidRelease`.
    pub fn create_release(&self, name: &str, title: &str, description: &str) -> Result<ReleaseView, Error> {
        let release =
            Release::new(name, title)?.apply(&[ReleaseOp::SetDescription { description: description.to_owned() }])?;
        self.plans.create_release(&release)?;
        self.emit_release(name);
        self.get_release(name)
    }

    /// Applies `ops` atomically. A need must name plans of this release (`NeedNotInRelease`), a
    /// layer must be a valid layer name, and a shipped release refuses everything.
    pub fn update_release(&self, name: &str, ops: &[ReleaseOp]) -> Result<ReleaseView, Error> {
        for op in ops {
            if let ReleaseOp::SetLayer { layer: Some(layer) } = op {
                validate_layer_name(layer)?;
            }
        }
        let members: Vec<String> = self
            .list_plans()?
            .into_iter()
            .filter(|s| s.parent.is_none() && s.release.as_deref() == Some(name))
            .map(|s| s.name)
            .collect();
        self.plans.modify_release(name, |release| {
            let next = release.apply(ops)?;
            for need in &next.needs {
                for plan in [&need.plan, &need.needs] {
                    if !members.contains(plan) {
                        return Err(Error::NeedNotInRelease { release: name.to_owned(), plan: plan.clone() });
                    }
                }
            }
            Ok(next)
        })?;
        self.emit_release(name);
        self.get_release(name)
    }

    /// Signs the release off. Refused with `ReleaseNotReady` unless every plan is complete and
    /// nothing is blocked (and there is at least one plan).
    pub fn ship_release(&self, name: &str) -> Result<ReleaseView, Error> {
        let at = self.clock.now_millis();
        let before = self.get_release(name)?;
        if before.status != ReleaseStatus::Ready {
            return Err(match before.status {
                ReleaseStatus::Shipped => cel_core::ReleaseError::Shipped.into(),
                status => Error::ReleaseNotReady { release: name.to_owned(), status },
            });
        }
        self.plans.modify_release(name, |release| Ok(release.ship(at)?))?;
        self.emit_release(name);
        self.get_release(name)
    }

    /// Fails with `UnknownRelease`, and with `ReleaseInUse` while any plan ships with it.
    pub fn delete_release(&self, name: &str) -> Result<(), Error> {
        let view = self.get_release(name)?;
        if let Some(plan) = view.plans.first() {
            return Err(Error::ReleaseInUse { release: name.to_owned(), plan: plan.name.clone() });
        }
        self.plans.delete_release(name)?;
        self.emit_release(name);
        Ok(())
    }

    /// `create_plan` that puts the new plan into `release` in the same step, or creates nothing.
    pub fn create_release_plan(
        &self,
        release: &str,
        name: &str,
        title: &str,
        description: &str,
    ) -> Result<Plan, Error> {
        self.require_open_release(release)?;
        let plan = Plan::new(name, title)?.apply(&[
            PlanOp::SetDescription { description: description.to_owned() },
            PlanOp::SetRelease { release: Some(release.to_owned()) },
        ])?;
        self.plans.create(&plan)?;
        self.emit_plan(name);
        self.emit_release(release);
        Ok(plan)
    }

    /// The release `name`, which must exist and not have shipped.
    pub(super) fn require_open_release(&self, name: &str) -> Result<Release, Error> {
        let release = self.plans.get_release(name)?.ok_or_else(|| Error::UnknownRelease(name.to_owned()))?;
        if release.shipped_at.is_some() {
            return Err(Error::ReleaseShipped(name.to_owned()));
        }
        Ok(release)
    }

    /// Checks the release moves of an edit of `before` into `next`: a plan joins only an open
    /// release, leaves only one that has not shipped, and only a top-level plan moves at all.
    pub(super) fn check_release_move(&self, before: &Plan, next: &Plan) -> Result<(), Error> {
        if before.release == next.release {
            return Ok(());
        }
        let plans = self.plan_snapshot()?;
        if let Some(parent) = plan_tree::parents(&plans).remove(&next.name) {
            return Err(Error::PlanNotTopLevel { plan: next.name.clone(), parent: parent.plan });
        }
        if let Some(from) = &before.release
            && self.plans.get_release(from)?.is_some_and(|r| r.shipped_at.is_some())
        {
            return Err(Error::ReleaseShipped(from.clone()));
        }
        if let Some(to) = &next.release {
            self.require_open_release(to)?;
        }
        Ok(())
    }
}

/// A top-level plan as its release sees it, counting the plans nested under it.
fn facts_of(plan: &Plan, summaries: &[PlanSummary], plans: &[Plan]) -> PlanFacts {
    let family: Vec<&Plan> = std::iter::once(plan)
        .chain(descendants(plan, summaries).iter().filter_map(|name| plans.iter().find(|p| &p.name == name)))
        .collect();
    PlanFacts {
        started: family.iter().any(|p| {
            p.nodes.iter().any(|n| n.kind == cel_core::PlanNodeKind::Task && n.status != PlanStatus::Proposed)
        }),
        complete: plan.is_complete(),
        blocked: family.iter().any(|p| !p.blocked().is_empty()),
    }
}

fn descendants(plan: &Plan, summaries: &[PlanSummary]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut frontier = vec![plan.name.clone()];
    while let Some(parent) = frontier.pop() {
        for child in summaries.iter().filter(|s| s.parent.as_ref().is_some_and(|p| p.plan == parent)) {
            if !found.contains(&child.name) {
                found.push(child.name.clone());
                frontier.push(child.name.clone());
            }
        }
    }
    found
}
