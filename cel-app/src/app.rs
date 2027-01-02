use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use cel_core::{
    ApplyError, Cel, Clock, Codebase, Composed, Conventions, Diff, Entropy, Facts, Id, IdGenerator, Layer,
    LifecycleEvent, LifecycleState, Merged, Model, NewMessage, Op, Plan, PlanNodeId, PlanOp, Ref, RuleDef, RuleName,
    apply_ops, apply_raw_ops, compose, diff, materialize, merge, serialize_cel,
};
use cel_extract::{Decision, IdMap, IdSource, Reconciled, ReviewItem, ReviewQueue, apply_decision};
use cel_rules::{EngineRegistry, RuleSet, Violation, merge_checked, merge_checked_against};
use serde::Serialize;
use tokio::sync::broadcast;
use xxhash_rust::xxh3::xxh3_64;

use crate::branches::LinkedBranch;
use crate::config::{AppConfig, NarrationLimits};
use crate::diagram::{Diagram, build_diagram};
use crate::error::Error;
use crate::event::{AppChange, AppEvent};
use crate::facts::FactSource;
use crate::narration::{
    Anchor, Annotation, AnnotationSeverity, AnnotationStatus, AnnotationView, Description, DescriptionView, Narration,
    NarrationView, NewAnnotation,
};
mod adrs;
mod chat;
mod codebases;
mod references;
mod releases;
pub use adrs::{AdrView, Decisions, HeldAdr};
pub use chat::{AgentPresence, ChatInbox, ChatScope, InboxMessage, MessageContext};
pub use codebases::{layer_naming_codebase, plan_naming_codebase};
pub use references::{Located, Resolved, Target};
pub use releases::ReleaseView;

use crate::plan_tree::{self, MAX_PLAN_TREE_DEPTH, PlanMap, PlanParent, PlanTree};
use crate::plans::PlanStore;
use crate::promote::StoredBase;
use crate::push_layer::{LayerPusher, PushedLayer};
use crate::search::{SearchHit, search_nodes};
use crate::source::ModelSource;
use crate::spec::build_spec;
use crate::store::{
    LayerListing, LayerOrigin, LayerRecord, LayerSeed, LayerStore, Pruned, changes_digest, validate_layer_name,
};
use crate::summary::{ChangeSummaries, CommitPair};

/// A layer as adapters show it, without the diff or spec text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerInfo {
    pub name: String,
    pub state: LifecycleState,
    pub has_spec: bool,
    /// Whether `apply_ops` and `apply_raw_ops` accept edits in the layer's state.
    pub editable: bool,
    /// Whether the state accepts no further events (merged or abandoned).
    pub terminal: bool,
    /// Elements the layer adds, modifies or removes against the base.
    pub change_count: usize,
    /// Annotations in status `Open`.
    pub open_annotations: usize,
    /// The most urgent severity among the open annotations; `None` without any.
    pub highest_open_severity: Option<AnnotationSeverity>,
    /// Whether the description was written against other changes than the layer has now; `None`
    /// without a description.
    pub description_stale: Option<bool>,
    /// Where the layer's code is written, sorted by codebase and name.
    pub branches: Vec<LinkedBranch>,
    /// Whether `App::promote` would be tried for the layer.
    pub promotable: bool,
    /// Whether `App::push_layer` would be tried for the layer.
    pub pushable: bool,
    /// What was last pushed of it.
    pub pushed: Option<PushedLayer>,
    /// Whether the repository has newer versions of what the layer changes than were pushed. Such a layer
    /// is promotable, which then only closes it.
    pub superseded: bool,
    pub created_at: u64,
    pub updated_at: u64,
    pub version: u64,
}

/// A plan as a list shows it. `done` and `total` count task nodes (see `Plan::progress`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanSummary {
    pub name: String,
    pub title: String,
    pub done: usize,
    pub total: usize,
    pub parent: Option<PlanParent>,
    /// Whether the plan's `complete` node is done.
    pub complete: bool,
    /// The nodes waiting on the person, in plan order.
    pub blocked: Vec<BlockedNode>,
    /// How many of the person's chat messages the agent has not read yet.
    pub unread: usize,
    /// The release the plan ships with: its own, or the one of the top-level plan above it.
    pub release: Option<String>,
}

/// A node that needs an answer from the person before it can go on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockedNode {
    pub node: PlanNodeId,
    pub title: String,
    pub question: String,
}

/// The base model, its rules and the conventions they read, and the content identity of the
/// cel they came from. A spec written against another identity is stale. The rules travel with
/// the model so a view never evaluates one base's rules over another's elements.
#[derive(Clone)]
pub(crate) struct BaseState {
    pub(crate) model: Model,
    pub(crate) rules: BTreeMap<RuleName, RuleDef>,
    pub(crate) conventions: Conventions,
    pub(crate) codebases: Vec<Codebase>,
    pub(crate) identity: String,
}

/// Identifies the content of `cel` by hashing its canonical files (XXH3-64, whose output is
/// fixed by its specification, so the same cel has the same identity in every process and
/// build). Not a security boundary: it only has to tell one base from another.
fn identity_of(cel: &Cel) -> Result<String, Error> {
    let mut bytes = Vec::new();
    for (path, text) in serialize_cel(cel)? {
        bytes.extend_from_slice(path.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(text.as_bytes());
        bytes.push(0);
    }
    Ok(format!("xxh3:{:016x}", xxh3_64(&bytes)))
}

/// The base with layers composed over it and the rules run over the result, ready to draw any
/// level of.
struct ComposedView {
    base: Model,
    composed: Composed,
    merged: Merged,
    violations: Vec<Violation>,
}

impl ComposedView {
    fn diagram(&self, focus: Option<&Id>) -> Result<Diagram, Error> {
        build_diagram(&self.base, &self.composed, &self.merged, focus, &self.violations)
    }
}

/// What a rule run over a view found. `new_violations` holds, for a view with layers, the
/// violations the base does not have; it is `None` for the base alone, where nothing can be new.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RuleReport {
    pub violations: Vec<Violation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_violations: Option<Vec<Violation>>,
}

/// The result of an accepted op batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
    pub layer: LayerInfo,
    /// Elements whose value in the layer's branch changed because of this batch.
    pub touched: BTreeSet<Ref>,
}

/// The use-case layer: every operation the HTTP and MCP adapters expose, over a base model that
/// mirrors main and a store of layers that overlay it.
///
/// Synchronous: nothing here waits on anything but a local lock, a git subprocess with a deadline
/// or the store, so adapters call it from blocking tasks. Safe to share across threads. Concurrent
/// edits of one layer are not serialized: the loser gets `Error::StaleVersion` and may retry.
///
/// Edits (`apply_ops`, `apply_raw_ops`) are accepted only for drafted layers, and only while a
/// layer is `Drafting` or `Implementing`. In the other states the layer's structure is under review or frozen, and
/// changing it would invalidate the approval it holds.
pub struct App<C: Clock + Clone, E: Entropy> {
    store: Arc<dyn LayerStore>,
    facts: Arc<dyn FactSource>,
    clock: C,
    ids: Mutex<IdGenerator<C, E>>,
    pub(crate) base: RwLock<BaseState>,
    pub(crate) engines: EngineRegistry,
    extraction: RwLock<Extraction>,
    events: broadcast::Sender<AppEvent>,
    config: AppConfig,
    /// What agents wrote about recent code changes, per node.
    summaries: RwLock<ChangeSummaries>,
    plans: PlanStore,
    /// When an agent last looked at each plan's chat.
    agents: Mutex<BTreeMap<String, AgentPresence>>,
    /// The model behind the base; `None` when it is not this app's to change.
    pub(crate) stored_base: Option<StoredBase>,
    /// Sends layers to the repository the base is read from; `None` when that is not set up.
    pub(crate) pusher: Option<LayerPusher>,
}

/// What code extraction has established: which id each code element holds, and the proposals a
/// human still has to confirm. The two change together, so they share one lock.
#[derive(Default)]
struct Extraction {
    ids: IdMap,
    review: ReviewQueue,
}

/// Lends the app's single id generator to `cel_extract`, so extraction and `next_id` never
/// hand out the same id.
struct AppIds<'a, C: Clock, E: Entropy>(&'a Mutex<IdGenerator<C, E>>);

impl<C: Clock, E: Entropy> IdSource for AppIds<'_, C, E> {
    fn next_id(&mut self) -> Result<Id, cel_extract::Error> {
        // Same poisoning argument as `App::next_id`.
        self.0.lock().unwrap_or_else(PoisonError::into_inner).next().map_err(cel_extract::Error::Core)
    }
}

/// A spec counts only while the base it was written against is still the base.
fn has_fresh_spec(record: &LayerRecord, identity: &str) -> bool {
    record.spec.is_some() && record.spec_base.as_deref() == Some(identity)
}

fn is_editable(state: LifecycleState) -> bool {
    matches!(state, LifecycleState::Drafting | LifecycleState::Implementing)
}

impl<C: Clock + Clone, E: Entropy> App<C, E> {
    /// Starts with an empty base. Fails with `InvalidConfig` when `config` does not validate.
    pub fn new(
        store: Arc<dyn LayerStore>,
        facts: Arc<dyn FactSource>,
        clock: C,
        entropy: E,
        config: AppConfig,
    ) -> Result<Self, Error> {
        config.validate()?;
        let (events, _) = broadcast::channel(config.event_capacity);
        Ok(Self {
            store,
            facts,
            ids: Mutex::new(IdGenerator::new(clock.clone(), entropy)),
            clock,
            base: RwLock::new(BaseState {
                model: Model::new(),
                rules: BTreeMap::new(),
                conventions: Conventions::default(),
                codebases: Vec::new(),
                identity: identity_of(&empty_cel())?,
            }),
            engines: EngineRegistry::with_defaults()?,
            extraction: RwLock::new(Extraction::default()),
            events,
            config,
            summaries: RwLock::new(ChangeSummaries::default()),
            plans: PlanStore::in_memory(),
            agents: Mutex::new(BTreeMap::new()),
            stored_base: None,
            pusher: None,
        })
    }

    /// This app keeping its plans in `plans` instead of in memory.
    pub fn with_plans(mut self, plans: PlanStore) -> Self {
        self.plans = plans;
        self
    }

    /// This app with the stored model behind its base, so that layers can be folded into it.
    pub fn with_stored_base(mut self, base: Option<StoredBase>) -> Self {
        self.stored_base = base;
        self
    }

    /// This app able to push layers to the project's repository.
    pub fn with_pusher(mut self, pusher: Option<LayerPusher>) -> Self {
        self.pusher = pusher;
        self
    }

    /// Receives an event for every successful mutation from now on. A receiver that falls
    /// `event_capacity` events behind gets `RecvError::Lagged` and should refresh everything.
    pub fn subscribe(&self) -> broadcast::Receiver<AppEvent> {
        self.events.subscribe()
    }

    pub(crate) fn emit(&self, layer: Option<&LayerRecord>, change: AppChange) {
        let (layer, version) = layer.map_or((None, None), |r| (Some(r.name.clone()), Some(r.version)));
        // Sending fails only when nobody is subscribed, which is a normal state.
        let _ = self.events.send(AppEvent { layer, version, change });
    }

    fn emit_plan(&self, name: &str) {
        // Sending fails only when nobody is subscribed, which is a normal state.
        let _ = self.events.send(AppEvent {
            layer: None,
            version: None,
            change: AppChange::PlanChanged { name: name.to_owned() },
        });
    }

    fn emit_plans(&self, names: &[String]) {
        for name in names {
            self.emit_plan(name);
        }
    }

    fn plan_snapshot(&self) -> Result<PlanMap, Error> {
        Ok(plan_tree::snapshot(self.plans.list()?))
    }

    /// Every plan with its progress and the node it hangs from, ordered by name.
    pub fn list_plans(&self) -> Result<Vec<PlanSummary>, Error> {
        let plans = self.plan_snapshot()?;
        let parents = plan_tree::parents(&plans);
        let releases: Vec<Option<String>> =
            plans.keys().map(|name| plan_tree::release_of(&plans, &parents, name)).collect();
        Ok(plans
            .into_values()
            .zip(releases)
            .map(|(plan, release)| {
                let (done, total) = plan.progress();
                let blocked = plan
                    .blocked()
                    .into_iter()
                    .map(|node| BlockedNode {
                        node: node.id.clone(),
                        title: node.title.clone(),
                        question: node.blocker.clone().unwrap_or_default(),
                    })
                    .collect();
                PlanSummary {
                    release,
                    complete: plan.is_complete(),
                    blocked,
                    unread: plan.unread_for_agent().len(),
                    parent: parents.get(&plan.name).cloned(),
                    name: plan.name,
                    title: plan.title,
                    done,
                    total,
                }
            })
            .collect())
    }

    /// Fails with `UnknownPlan` (or `InvalidPlan` for a bad name).
    pub fn get_plan(&self, name: &str) -> Result<Plan, Error> {
        self.plans.get(name)?.ok_or_else(|| Error::UnknownPlan(name.to_owned()))
    }

    /// The plan `name` with the plans nested under its nodes, down to `MAX_PLAN_TREE_DEPTH`
    /// levels. Fails with `UnknownPlan` for `name` or for a link to a plan that is gone.
    pub fn plan_tree(&self, name: &str) -> Result<PlanTree, Error> {
        plan_tree::tree(&self.plan_snapshot()?, name, MAX_PLAN_TREE_DEPTH)
    }

    /// The node the plan `name` hangs from, or `None` for a top-level plan. Fails with
    /// `UnknownPlan` when there is no such plan.
    pub fn plan_parent(&self, name: &str) -> Result<Option<PlanParent>, Error> {
        let plans = self.plan_snapshot()?;
        if !plans.contains_key(name) {
            return Err(Error::UnknownPlan(name.to_owned()));
        }
        Ok(plan_tree::parents(&plans).remove(name))
    }

    /// A new plan holding only `start` and `complete`. Fails with `InvalidPlan` when a field does
    /// not validate and `PlanExists` when the name is taken.
    pub fn create_plan(&self, name: &str, title: &str, description: &str) -> Result<Plan, Error> {
        let plan = Plan::new(name, title)?.apply(&[PlanOp::SetDescription { description: description.to_owned() }])?;
        self.plans.create(&plan)?;
        self.emit_plan(name);
        Ok(plan)
    }

    /// `create_plan` that also links the new plan to `parent`, or creates nothing: it fails with
    /// what `create_plan` and `apply_plan_ops` fail with, and a refused link takes the new plan
    /// back out before any event is sent.
    pub fn create_child_plan(
        &self,
        parent: &PlanParent,
        name: &str,
        title: &str,
        description: &str,
    ) -> Result<Plan, Error> {
        let plan = Plan::new(name, title)?.apply(&[PlanOp::SetDescription { description: description.to_owned() }])?;
        self.plans.create(&plan)?;
        let link = PlanOp::LinkPlan { id: parent.node.clone(), plan: Some(name.to_owned()) };
        match self.apply_plan_ops_quietly(&parent.plan, &[link]) {
            Ok((_, mut affected)) => {
                affected.push(name.to_owned());
                self.emit_plans(&affected);
                Ok(plan)
            }
            Err(refusal) => {
                self.plans.delete(name)?;
                Err(refusal)
            }
        }
    }

    /// Applies `ops` to the plan atomically: all of them or none. Fails with `UnknownPlan`,
    /// `InvalidLayerName` for a layer link naming no valid layer, and `InvalidPlan` for every
    /// refused edit. A link to a layer or node that does not exist is accepted: plans are drafts.
    ///
    /// A link to a child plan is refused with `UnknownPlan` (no such plan), `PlanHasParent` or
    /// `PlanCycle`, and a node with a child plan cannot become done until that plan is complete
    /// (`ChildPlanIncomplete`). A `block` also puts its question in the chat, where a reference that
    /// leads nowhere is refused with `UnknownReference`. The plans a change reaches (the plan, its
    /// ancestors, the children linked or unlinked) each get an event.
    pub fn apply_plan_ops(&self, name: &str, ops: &[PlanOp]) -> Result<Plan, Error> {
        let before = self.plans.get(name)?.and_then(|plan| plan.release);
        let (plan, affected) = self.apply_plan_ops_quietly(name, ops)?;
        self.emit_plans(&affected);
        if before != plan.release {
            for release in before.iter().chain(plan.release.iter()) {
                self.emit_release(release);
            }
        }
        Ok(plan)
    }

    /// `apply_plan_ops` without the events: the new plan and the names that need one.
    fn apply_plan_ops_quietly(&self, name: &str, ops: &[PlanOp]) -> Result<(Plan, Vec<String>), Error> {
        for op in ops {
            match op {
                PlanOp::LinkLayer { link: Some(link), .. } => validate_layer_name(&link.layer)?,
                PlanOp::AddRef { reference, .. } => {
                    self.check_codebase_names(std::iter::once(reference.codebase.as_deref()))?;
                }
                _ => {}
            }
        }
        let mut plans = self.plan_snapshot()?;
        let before = plans.get(name).ok_or_else(|| Error::UnknownPlan(name.to_owned()))?.clone();
        let next = before.apply(ops)?;
        self.check_release_move(&before, &next)?;
        plans.insert(name.to_owned(), next.clone());
        plan_tree::check_links(&plans, &before, &next)?;
        if before.is_complete() && !next.is_complete() {
            self.check_reopen(&plans, name)?;
        }
        let asked: Vec<(&PlanNodeId, &str)> = ops
            .iter()
            .filter_map(|op| match op {
                PlanOp::Block { id, question } => Some((id, question.as_str())),
                _ => None,
            })
            .collect();
        for (_, question) in &asked {
            self.check_references(&plans, name, question)?;
        }
        let affected = plan_tree::affected(&plans, &before, &next);
        let at = self.clock.now_millis();
        // The store's lock covers only this write: a link checked above can go stale if another
        // plan changes in between, which one server owning the store does not allow.
        let stored = self.plans.modify(name, |plan| {
            let mut edited = plan.apply(ops)?;
            for (node, _) in &asked {
                edited = edited.post_question(node, at)?;
            }
            Ok(edited)
        })?;
        Ok((stored, affected))
    }

    /// Whether the finished plan `name` may take new work: not once the step it hangs from is done,
    /// or its release has shipped.
    fn check_reopen(&self, plans: &PlanMap, name: &str) -> Result<(), Error> {
        let parents = plan_tree::parents(plans);
        if let Some(parent) = parents.get(name)
            && plans
                .get(&parent.plan)
                .and_then(|plan| plan.node(&parent.node))
                .is_some_and(|n| n.status == cel_core::PlanStatus::Done)
        {
            return Err(Error::ChildPlanIncomplete { node: parent.node.clone(), child: name.to_owned() });
        }
        if let Some(release) = plan_tree::release_of(plans, &parents, name)
            && self.plans.get_release(&release)?.is_some_and(|r| r.shipped_at.is_some())
        {
            return Err(Error::ReleaseShipped(release));
        }
        Ok(())
    }

    /// Announces `plan` and the plans above it, which show whether it is complete.
    fn emit_plan_and_ancestors(&self, plan: &Plan) {
        // The edit is already stored, so an unreadable neighbour must not make it look refused.
        let names = self.plan_snapshot().map(|plans| plan_tree::affected(&plans, plan, plan));
        self.emit_plans(&names.unwrap_or_else(|_| vec![plan.name.clone()]));
    }

    /// Adds a chat line to the plan, stamped with the app's clock, and returns the plan with it as
    /// its last message. A line from the person also answers the question it is about (see
    /// `Plan::post`). Fails with `UnknownPlan`, with `InvalidPlan` for text or a topic the plan
    /// refuses, and with `UnknownReference` when an agent refers to something that is not there.
    pub fn post_plan_message(&self, name: &str, new: &NewMessage) -> Result<Plan, Error> {
        if new.author == cel_core::Author::Agent {
            self.check_references(&self.plan_snapshot()?, name, &new.text)?;
        }
        let at = self.clock.now_millis();
        let plan = self.plans.modify(name, |plan| Ok(plan.post(new, at)?))?;
        self.emit_plan_and_ancestors(&plan);
        Ok(plan)
    }

    /// The person's pick on a decision: takes the decision as `option` and leaves a chat line for
    /// the agent saying what was chosen, in one write. Fails with `UnknownPlan` and with
    /// `InvalidPlan` when the node is not an open decision or has no such option.
    pub fn decide_plan(&self, name: &str, node: &PlanNodeId, option: &PlanNodeId) -> Result<Plan, Error> {
        let at = self.clock.now_millis();
        let plan = self.plans.modify(name, |plan| {
            let asked = plan.node(node).and_then(|open| plan.open_question(open));
            let decided = plan.apply(&[PlanOp::Decide { id: node.clone(), option: option.clone() }])?;
            Ok(decided.post_pick(node, option, asked, at)?)
        })?;
        self.emit_plan_and_ancestors(&plan);
        Ok(plan)
    }

    /// Fails with `UnknownPlan`, and with `PlanInUse` while the plan is the child of another.
    pub fn delete_plan(&self, name: &str) -> Result<(), Error> {
        let plans = self.plan_snapshot()?;
        if let Some(parent) = plan_tree::parents(&plans).remove(name) {
            return Err(Error::PlanInUse { plan: name.to_owned(), parent: parent.plan });
        }
        let orphans: Vec<String> = plans
            .get(name)
            .into_iter()
            .flat_map(|plan| plan.nodes.iter().filter_map(|node| node.child_plan.clone()))
            .collect();
        let release = plans.get(name).and_then(|plan| plan.release.clone());
        self.plans.delete(name)?;
        self.emit_plan(name);
        self.emit_plans(&orphans);
        if let Some(release) = release {
            self.emit_release(&release);
        }
        Ok(())
    }

    /// Announces that the record of `layer` was brought in from the store's remote. A layer the
    /// app does not know is skipped without error (the next refresh sorts it out); a record that
    /// cannot be read fails, so the caller can report it without failing the others.
    pub fn record_arrived(&self, layer: &str) -> Result<(), Error> {
        if let Some(record) = self.store.get(layer)? {
            self.emit(Some(&record), AppChange::RecordArrived);
        }
        Ok(())
    }

    /// Announces plans and releases that the store's remote changed or removed.
    pub fn plans_arrived(&self, plans: &[String], releases: &[String]) {
        self.emit_plans(plans);
        for release in releases {
            self.emit_release(release);
        }
    }

    /// A fresh element id, strictly increasing within this app. Fails when the injected clock
    /// is out of range or the random part is exhausted.
    pub fn next_id(&self) -> Result<Id, Error> {
        // A poisoned generator is still monotone: a panic cannot leave `last` half-written.
        Ok(self.ids.lock().unwrap_or_else(PoisonError::into_inner).next()?)
    }

    /// The base with `layers` merged over it in the given order, as `diagram` sees it. Fails
    /// with `UnknownLayer` or `DuplicateLayer`.
    pub fn composed_model(&self, layers: &[String]) -> Result<Model, Error> {
        let base = self.base();
        let layers = self.layers_in_order(layers)?;
        Ok(merge(&base, &layers).model)
    }

    /// A copy of the base model.
    pub fn base(&self) -> Model {
        self.base_snapshot().0
    }

    /// The base and its content identity, read together so they always belong to each other.
    fn base_snapshot(&self) -> (Model, String) {
        let base = self.base.read().unwrap_or_else(PoisonError::into_inner);
        (base.model.clone(), base.identity.clone())
    }

    /// Layers drafted in the app are editable; a branch layer's content lives in git, so it
    /// refuses edits whatever its lifecycle state. The record says which it is, so this holds
    /// across restarts.
    fn accepts_edits(&self, record: &LayerRecord) -> bool {
        is_editable(record.state) && record.origin == LayerOrigin::Draft
    }

    fn info(&self, record: &LayerRecord, identity: &str) -> LayerInfo {
        let open = record.narration.annotations.iter().filter(|annotation| annotation.status == AnnotationStatus::Open);
        LayerInfo {
            name: record.name.clone(),
            state: record.state,
            has_spec: has_fresh_spec(record, identity),
            editable: self.accepts_edits(record),
            terminal: record.state.is_terminal(),
            change_count: record.changes.len(),
            open_annotations: open.clone().count(),
            highest_open_severity: open.map(|annotation| annotation.severity).max(),
            description_stale: record.narration.description.as_ref().map(|description| {
                // `info` is infallible and the app has no logger: changes that cannot be encoded match no
                // description, so stale is the safe answer (it asks the author to describe again).
                changes_digest(&record.changes).map_or(true, |digest| digest != description.changes_digest)
            }),
            branches: record.branches.clone(),
            promotable: self.offers_promotion(record),
            pushable: self.offers_push(record),
            pushed: record.pushed.clone(),
            superseded: self.stored_base.is_none() && self.is_superseded(record),
            created_at: record.created_at,
            updated_at: record.updated_at,
            version: record.version,
        }
    }

    fn current_identity(&self) -> String {
        self.base.read().unwrap_or_else(PoisonError::into_inner).identity.clone()
    }

    /// Replaces the base with `model` and no rules. See `set_base_cel`.
    pub fn set_base(&self, model: Model) -> Result<(), Error> {
        self.set_base_cel(Cel { manifest: None, guide: None, model, rules: BTreeMap::new() })
    }

    /// Replaces the base with the cel's model, rules and manifest conventions (the defaults
    /// without a manifest). Layers keep their diffs and now overlay the new base; their specs go
    /// stale unless the new base has the same content as the old (identity is by content, so
    /// setting an identical base, or restarting over an unchanged one, keeps them fresh). Fails with `Core(InvalidModel)` when the model is inconsistent, and with
    /// `Rules(UnknownEngine)` when a rule names an engine nobody registered; either way the
    /// previous base stays.
    pub fn set_base_cel(&self, cel: Cel) -> Result<(), Error> {
        let issues = cel.model.validate();
        if !issues.is_empty() {
            return Err(cel_core::Error::InvalidModel(issues).into());
        }
        for rule in cel.rules.values() {
            self.engines.get(rule.engine())?;
        }
        let conventions = cel.manifest.as_ref().map(|m| m.conventions().clone()).unwrap_or_default();
        let codebases = cel.manifest.as_ref().map(|m| m.codebases().to_vec()).unwrap_or_default();
        let identity = identity_of(&cel)?;
        let mut base = self.base.write().unwrap_or_else(PoisonError::into_inner);
        *base = BaseState { model: cel.model, rules: cel.rules, conventions, codebases, identity };
        drop(base);
        self.emit(None, AppChange::BaseSet);
        Ok(())
    }

    /// The codebases the base's manifest lists; empty for a project of one repository.
    pub fn codebases(&self) -> Vec<Codebase> {
        self.base.read().unwrap_or_else(PoisonError::into_inner).codebases.clone()
    }

    /// Fails with `UnknownCodebase` when one of the `named` codebases is not listed, and with
    /// `CodebaseRequired` for a reference that names none while there are several.
    pub(crate) fn check_codebase_names<'a>(&self, named: impl Iterator<Item = Option<&'a str>>) -> Result<(), Error> {
        let listed = self.codebases();
        for name in named {
            match name {
                Some(name) if listed.iter().all(|c| c.name != name) => {
                    return Err(Error::UnknownCodebase(name.to_owned()));
                }
                None if listed.len() > 1 => {
                    return Err(Error::CodebaseRequired(listed.into_iter().map(|c| c.name).collect()));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// `set_base_cel` with the cel read from `source`.
    pub fn load_base(&self, source: &dyn ModelSource) -> Result<(), Error> {
        self.set_base_cel(source.load_cel()?)
    }

    pub(crate) fn now_millis(&self) -> u64 {
        self.clock.now_millis()
    }

    /// Stores `record` over the version it was read at, and announces `change`.
    pub(crate) fn write_record(&self, record: LayerRecord, change: AppChange) -> Result<LayerRecord, Error> {
        let stored = self.store.put(record)?;
        self.emit(Some(&stored), change);
        Ok(stored)
    }

    pub(crate) fn record(&self, name: &str) -> Result<LayerRecord, Error> {
        self.store.get(name)?.ok_or_else(|| Error::UnknownLayer(name.to_owned()))
    }

    fn new_record(&self, name: &str, origin: LayerOrigin, changes: Diff) -> Result<LayerRecord, Error> {
        validate_layer_name(name)?;
        let now = self.clock.now_millis();
        Ok(LayerRecord {
            name: name.to_owned(),
            origin,
            state: LifecycleState::Drafting,
            changes,
            spec: None,
            spec_base: None,
            created_at: now,
            updated_at: now,
            narration: Narration::default(),
            branches: Vec::new(),
            pushed: None,
            version: 0,
        })
    }

    /// A new `Drafting` layer whose branch equals the current base, so it has no changes yet.
    /// Fails with `InvalidLayerName` or `LayerExists`.
    pub fn create_layer(&self, name: &str) -> Result<LayerInfo, Error> {
        let stored = self.store.put(self.new_record(name, LayerOrigin::Draft, Diff::new())?)?;
        self.emit(Some(&stored), AppChange::LayerCreated);
        Ok(self.info(&stored, &self.current_identity()))
    }

    /// A new `Drafting` layer whose branch is the model `source` loads, stored as its diff against
    /// the current base.
    pub fn load_layer(&self, name: &str, source: &dyn ModelSource) -> Result<LayerInfo, Error> {
        validate_layer_name(name)?;
        let branch = source.load()?;
        let changes = diff(&self.base(), &branch);
        let stored = self.store.put(self.new_record(name, LayerOrigin::Draft, changes)?)?;
        self.emit(Some(&stored), AppChange::LayerLoaded);
        Ok(self.info(&stored, &self.current_identity()))
    }

    /// Installs a layer whose branch is `branch`, stored as its diff against the current base,
    /// with `Branch` origin: `apply_ops` and `apply_raw_ops` refuse it with `BranchLayerNotEditable`
    /// whatever its state. For layers whose truth lives elsewhere, such as a git branch.
    ///
    /// A `Branch` record already stored under `name` is adopted rather than refused: with a
    /// persistent store, the layers of an earlier run are still there, and their lifecycle state
    /// must survive. The adopted record keeps its state and timestamps, takes `branch`'s diff, and
    /// loses its spec when the diff differs. With no record of its own, the layer starts from
    /// `seed` (see `LayerSeed`), under the same rule for the spec.
    ///
    /// Fails with `InvalidLayerName`, and with `LayerExists` when a `Draft` already uses `name`:
    /// a draft is never taken over.
    pub fn load_read_only_layer(&self, name: &str, branch: &Model, seed: &LayerSeed<'_>) -> Result<LayerInfo, Error> {
        let changes = diff(&self.base(), branch);
        let record = self.new_record(name, LayerOrigin::Branch, changes)?;
        let stored = self.store_branch_layer(record, seed)?;
        self.emit(Some(&stored), AppChange::LayerLoaded);
        Ok(self.info(&stored, &self.current_identity()))
    }

    /// Stores `fresh` as a new layer, or, when the name is taken by a branch layer, writes its
    /// changes onto the stored record.
    fn store_branch_layer(&self, fresh: LayerRecord, seed: &LayerSeed<'_>) -> Result<LayerRecord, Error> {
        let existing = match self.store.get(&fresh.name)? {
            Some(existing) if existing.origin == LayerOrigin::Draft => return Err(Error::LayerExists(fresh.name)),
            Some(existing) => existing,
            None => {
                let Some(seed) = self.find_seed(seed)? else {
                    return self.store.put(fresh);
                };
                // The seed's changes were diffed against its author's base; a spec survives only
                // when they still equal ours.
                let same = seed.changes == fresh.changes;
                let (spec, spec_base) = if same { (seed.spec, seed.spec_base) } else { (None, None) };
                let updated_at = if same { seed.updated_at } else { fresh.updated_at };
                let started = LayerRecord {
                    state: seed.state,
                    created_at: seed.created_at,
                    narration: seed.narration,
                    branches: seed.branches,
                    ..fresh
                };
                return self.store.put(LayerRecord { spec, spec_base, updated_at, ..started });
            }
        };
        if existing.changes == fresh.changes {
            return Ok(existing);
        }
        let updated = LayerRecord {
            changes: fresh.changes,
            spec: None,
            spec_base: None,
            updated_at: self.clock.now_millis(),
            ..existing
        };
        self.store.put(updated)
    }

    /// The record a new branch layer starts from: the first live `Branch` record among
    /// `seed.siblings`, else the fetched record of `seed.fetched_branch`.
    fn find_seed(&self, seed: &LayerSeed<'_>) -> Result<Option<LayerRecord>, Error> {
        for sibling in seed.siblings {
            if let Some(record) = self.store.get(sibling)?.filter(|record| record.origin == LayerOrigin::Branch) {
                return Ok(Some(record));
            }
        }
        seed.fetched_branch.map(|source| self.store.seed_from_remote(source)).transpose().map(Option::flatten)
    }

    /// Makes `branch` the layer's model: its diff against the current base is recomputed and its
    /// spec goes stale. State, name and read-only status are kept. A branch whose diff equals the
    /// stored one changes and announces nothing. Fails with `UnknownLayer` or `StaleVersion`.
    pub fn replace_layer_model(&self, name: &str, branch: &Model) -> Result<LayerInfo, Error> {
        let record = self.record(name)?;
        let identity = self.current_identity();
        let changes = diff(&self.base(), branch);
        if changes == record.changes {
            return Ok(self.info(&record, &identity));
        }
        let updated =
            LayerRecord { changes, spec: None, spec_base: None, updated_at: self.clock.now_millis(), ..record };
        let stored = self.store.put(updated)?;
        self.emit(Some(&stored), AppChange::LayerReplaced);
        Ok(self.info(&stored, &identity))
    }

    /// Deletes the layer, whatever its state. Fails with `UnknownLayer`.
    pub fn remove_layer(&self, name: &str) -> Result<(), Error> {
        let removed = self.store.remove(name)?;
        self.emit(Some(&removed), AppChange::LayerRemoved);
        Ok(())
    }

    /// `remove_layer` for a layer that mirrors a branch: fails with `LayerExists` and removes
    /// nothing when the name now belongs to a draft, and with `UnknownLayer` when there is none.
    pub fn remove_branch_layer(&self, name: &str) -> Result<(), Error> {
        let removed = self.store.remove_branch(name)?;
        self.emit(Some(&removed), AppChange::LayerRemoved);
        Ok(())
    }

    /// Whether edits to the layer are accepted right now: the same rule `apply_ops` enforces.
    /// Fails with `UnknownLayer`.
    pub fn is_editable(&self, name: &str) -> Result<bool, Error> {
        Ok(self.accepts_edits(&self.record(name)?))
    }

    /// One layer's summary. Fails with `UnknownLayer`.
    pub fn layer(&self, name: &str) -> Result<LayerInfo, Error> {
        Ok(self.info(&self.record(name)?, &self.current_identity()))
    }

    /// Every readable layer, ordered by name. Layers whose record cannot be read are not here;
    /// `unreadable_layers` names them.
    pub fn layers(&self) -> Result<Vec<LayerInfo>, Error> {
        let identity = self.current_identity();
        Ok(self.store.list()?.records.iter().map(|record| self.info(record, &identity)).collect())
    }

    /// `(name, reason)` for each stored layer whose record cannot be read (an unknown schema or
    /// version, corruption, an invalid name), ordered by name. Such a layer is refused rather than
    /// guessed at, so the operator needs to know it is there.
    pub fn unreadable_layers(&self) -> Result<Vec<(String, String)>, Error> {
        let LayerListing { unreadable, .. } = self.store.list()?;
        Ok(unreadable.into_iter().map(|(name, error)| (name, error.to_string())).collect())
    }

    /// Names of the layers removed here whose teammate's later work is shown anyway (see
    /// `GitLayerStore`), ordered by name.
    pub fn resurfaced_layers(&self) -> Result<Vec<String>, Error> {
        Ok(self.store.list()?.resurfaced)
    }

    /// Names of the persisted branch layers a restarted watcher still has to account for; empty
    /// for a store that forgets on exit.
    pub fn branch_layers(&self) -> Result<BTreeSet<String>, Error> {
        self.store.branch_layers()
    }

    /// Deletes the persisted branch layers not named in `keep`; drafts are never touched. See
    /// `LayerStore::prune_orphans`.
    pub fn prune_orphans(&self, keep: &BTreeSet<String>) -> Result<Pruned, Error> {
        self.store.prune_orphans(keep)
    }

    /// The layer's spec, if one was generated and is still current: an edit to the layer or a new
    /// base makes it stale, and a stale spec is not returned.
    pub fn spec(&self, name: &str) -> Result<Option<String>, Error> {
        let record = self.record(name)?;
        Ok(has_fresh_spec(&record, &self.current_identity()).then_some(record.spec).flatten())
    }

    /// The layer's changes against the current base.
    pub fn diff(&self, name: &str) -> Result<Diff, Error> {
        Ok(self.record(name)?.changes)
    }

    fn branch_model(base: &Model, record: &LayerRecord) -> Model {
        let layer = Layer { name: record.name.clone(), changes: record.changes.clone() };
        materialize(base, &compose(&[layer]))
    }

    fn edit(&self, name: &str, run: impl FnOnce(&Model) -> Result<Model, ApplyError>) -> Result<Applied, Error> {
        let record = self.record(name)?;
        if record.origin == LayerOrigin::Branch {
            return Err(Error::BranchLayerNotEditable { layer: name.to_owned() });
        }
        if !self.accepts_edits(&record) {
            return Err(Error::LayerNotEditable { layer: name.to_owned(), state: record.state });
        }
        let (base, identity) = self.base_snapshot();
        let before = Self::branch_model(&base, &record);
        let after = run(&before)?;
        let touched: BTreeSet<Ref> = diff(&before, &after).into_keys().collect();
        for node in touched.iter().filter_map(|r| if let Ref::Node(id) = r { after.nodes.get(id) } else { None }) {
            if before.nodes.get(&node.id).is_none_or(|old| old.code_refs != node.code_refs) {
                self.check_codebase_names(node.code_refs.iter().map(|r| r.codebase.as_deref()))?;
            }
        }
        if touched.is_empty() {
            return Ok(Applied { layer: self.info(&record, &identity), touched });
        }
        // The spec describes the old diff, so any change to the diff retires it.
        let updated = LayerRecord {
            changes: diff(&base, &after),
            spec: None,
            spec_base: None,
            updated_at: self.clock.now_millis(),
            ..record
        };
        let stored = self.store.put(updated)?;
        self.emit(Some(&stored), AppChange::OpsApplied { touched: touched.clone() });
        Ok(Applied { layer: self.info(&stored, &identity), touched })
    }

    /// Applies `ops` to the layer's branch atomically: all of them or none. Fails with
    /// `BranchLayerNotEditable` for a layer read from a branch, with `LayerNotEditable` for a draft
    /// outside `Drafting` and `Implementing`, and with `Apply` naming the first op the core rejected.
    pub fn apply_ops(&self, name: &str, ops: &[Op]) -> Result<Applied, Error> {
        self.edit(name, |model| apply_ops(model, ops))
    }

    /// `apply_ops` for ops that are still JSON; a malformed op fails at its own index.
    pub fn apply_raw_ops(&self, name: &str, raw: &[serde_json::Value]) -> Result<Applied, Error> {
        self.edit(name, |model| apply_raw_ops(model, raw))
    }

    /// A draft has no branch, so it has no head to be merged into main: `head_is_ancestor_of_main`
    /// never holds for it and `Merge` fails its guard, even when a branch of the same name exists
    /// (that branch is a different line of work, which the watcher keeps out of the layer list).
    fn facts_for(&self, record: &LayerRecord) -> Result<Facts, Error> {
        let head_is_ancestor_of_main = match record.origin {
            LayerOrigin::Draft => false,
            // Every branch of its code has to be in as well.
            LayerOrigin::Branch => {
                record.branches.iter().all(|branch| branch.merged)
                    && self.facts.head_is_ancestor_of_main(&record.name)?
            }
        };
        Ok(Facts { has_spec: has_fresh_spec(record, &self.current_identity()), head_is_ancestor_of_main })
    }

    /// Takes one lifecycle step and returns the new state. Fails with the core's
    /// `InvalidTransition` or `GuardFailed` (inside `Core`) when the step is not allowed. Entry
    /// actions such as reconciling the base after a merge are the caller's.
    pub fn transition(&self, name: &str, event: LifecycleEvent) -> Result<LifecycleState, Error> {
        let record = self.record(name)?;
        let facts = self.facts_for(&record)?;
        let next = record.state.apply(event, facts)?;
        let from = record.state;
        let updated = LayerRecord { state: next, updated_at: self.clock.now_millis(), ..record };
        let stored = self.store.put(updated)?;
        self.emit(Some(&stored), AppChange::Transitioned { from, event, to: next });
        Ok(next)
    }

    /// Events accepted in the layer's current state and facts, in the core's declaration order.
    pub fn valid_events(&self, name: &str) -> Result<Vec<LifecycleEvent>, Error> {
        let record = self.record(name)?;
        Ok(record.state.valid_events(self.facts_for(&record)?))
    }

    fn layers_in_order(&self, names: &[String]) -> Result<Vec<Layer>, Error> {
        let mut seen = BTreeSet::new();
        let mut layers = Vec::with_capacity(names.len());
        for name in names {
            if !seen.insert(name) {
                return Err(Error::DuplicateLayer(name.clone()));
            }
            let record = self.record(name)?;
            layers.push(Layer { name: record.name, changes: record.changes });
        }
        Ok(layers)
    }

    /// The level under `focus` (the top level for `None`) of the base with `layers` composed over
    /// it in the given order; later layers win. Elements the base's rules flag in that composed
    /// view carry `violations`. Rules come from the base only: a layer cannot add or change one,
    /// so a branch's rule edits take effect once merged. Fails with `UnknownLayer`,
    /// `DuplicateLayer`, `Core(UnknownNode)` for a focus that does not exist in the composed view,
    /// or `Rules` when a rule cannot run.
    pub fn diagram(&self, focus: Option<&Id>, layers: &[String]) -> Result<Diagram, Error> {
        self.composed_view(layers, true)?.diagram(focus)
    }

    /// `diagram` for several levels of one composed view, in the order of `levels`. The merge and
    /// the rule run happen once for all of them, and not at all when `rules` is false, which leaves
    /// every `violations` empty.
    pub fn diagrams(&self, levels: &[Option<&Id>], layers: &[String], rules: bool) -> Result<Vec<Diagram>, Error> {
        let view = self.composed_view(layers, rules)?;
        levels.iter().map(|focus| view.diagram(*focus)).collect()
    }

    fn composed_view(&self, layers: &[String], rules: bool) -> Result<ComposedView, Error> {
        let state = self.base.read().unwrap_or_else(PoisonError::into_inner).clone();
        let layers = self.layers_in_order(layers)?;
        let composed = compose(&layers);
        let merged = merge(&state.model, &layers);
        let violations = match self.rule_set(&state, &[])? {
            Some(set) if rules => set.run(&merged.model)?,
            _ => Vec::new(),
        };
        Ok(ComposedView { base: state.model, composed, merged, violations })
    }

    /// The base's rules over the base alone (no `layers`) or over the base with `layers` merged
    /// onto it, and for a layer view the violations the base does not have. `selection` limits the
    /// run to the named rules; empty runs them all. Fails with `Rules(UnknownRule)` for a name
    /// without a rule file and `Rules(UnknownEngine)` for a rule whose engine is not registered. A
    /// base without rules reports nothing.
    pub fn check_rules(&self, layers: &[String], selection: &[RuleName]) -> Result<RuleReport, Error> {
        let state = self.base.read().unwrap_or_else(PoisonError::into_inner).clone();
        let layers = self.layers_in_order(layers)?;
        let Some(set) = self.rule_set(&state, selection)? else {
            let new_violations = if layers.is_empty() { None } else { Some(Vec::new()) };
            return Ok(RuleReport { violations: Vec::new(), new_violations });
        };
        if layers.is_empty() {
            return Ok(RuleReport { violations: set.run(&state.model)?, new_violations: None });
        }
        let checked = merge_checked(&state.model, &layers, &set)?;
        Ok(RuleReport { violations: set.run(&checked.merged.model)?, new_violations: Some(checked.new_violations) })
    }

    /// For each layer of `layers`, the violations that layer alone introduces over the base, in the
    /// order of `layers`. The base's rules run once for the whole call, plus once per layer, where
    /// `check_rules` per layer would run three times each. A base without rules yields an empty
    /// list per layer. Fails with `UnknownLayer`, `DuplicateLayer` or `Rules` like `check_rules`.
    pub fn introduced_violations(&self, layers: &[String]) -> Result<Vec<Vec<Violation>>, Error> {
        let state = self.base.read().unwrap_or_else(PoisonError::into_inner).clone();
        let ordered = self.layers_in_order(layers)?;
        let Some(set) = self.rule_set(&state, &[])? else {
            return Ok(vec![Vec::new(); ordered.len()]);
        };
        let base_violations = set.run(&state.model)?;
        ordered
            .into_iter()
            .map(|layer| {
                let checked = merge_checked_against(&state.model, &[layer], &set, &base_violations)?;
                Ok(checked.new_violations)
            })
            .collect()
    }

    /// Whether the base has at least one rule file. Without any, a rule run reports nothing, which
    /// is not the same as a run that found no violations.
    pub fn rules_loaded(&self) -> bool {
        !self.base.read().unwrap_or_else(PoisonError::into_inner).rules.is_empty()
    }

    /// `None` when there is nothing to run: no rules and no selection.
    fn rule_set<'a>(&'a self, state: &'a BaseState, selection: &[RuleName]) -> Result<Option<RuleSet<'a>>, Error> {
        if state.rules.is_empty() && selection.is_empty() {
            return Ok(None);
        }
        let set = RuleSet::new(&state.rules, &state.conventions, &self.engines);
        Ok(Some(if selection.is_empty() { set } else { set.select(selection)? }))
    }

    /// Nodes of the composed model matching `query`, at most `search_limit`. Fails with
    /// `EmptyQuery` for a blank query.
    pub fn search(&self, query: &str, layers: &[String]) -> Result<Vec<SearchHit>, Error> {
        if query.trim().is_empty() {
            return Err(Error::EmptyQuery);
        }
        let merged = merge(&self.base(), &self.layers_in_order(layers)?);
        Ok(search_nodes(&merged.model, query.trim(), self.config.search_limit))
    }

    /// Writes the Markdown implementation spec of the layer's changes against the current base,
    /// stores it on the layer so `HasSpec` holds, and returns it. The spec stays valid until the
    /// layer's changes or the base change. Regenerating replaces it. Fails with
    /// `LayerTerminal` once the layer is merged or abandoned.
    pub fn generate_spec(&self, name: &str) -> Result<String, Error> {
        let record = self.record(name)?;
        if record.state.is_terminal() {
            return Err(Error::LayerTerminal { layer: name.to_owned(), state: record.state });
        }
        let (base, identity) = self.base_snapshot();
        let spec = build_spec(name, &base, &record.changes)?;
        let updated = LayerRecord {
            spec: Some(spec.clone()),
            spec_base: Some(identity),
            updated_at: self.clock.now_millis(),
            ..record
        };
        let stored = self.store.put(updated)?;
        self.emit(Some(&stored), AppChange::SpecGenerated);
        Ok(spec)
    }

    /// Reads, edits and stores the narration of `layer`, in every lifecycle state and on read-only
    /// layers alike. See `write_aside`.
    fn write_narration<T>(
        &self,
        layer: &str,
        edit: impl Fn(&LayerRecord, &mut Narration) -> Result<T, Error>,
    ) -> Result<(T, LayerRecord), Error> {
        self.write_aside(layer, AppChange::NarrationChanged, |record| {
            let mut narration = record.narration.clone();
            let out = edit(record, &mut narration)?;
            Ok((out, LayerRecord { narration, ..record.clone() }))
        })
    }

    /// Reads, edits and stores what is kept beside the structure of `layer` (its narration, its
    /// branches) as one compare-and-swap write, and announces `change`, unless `edit` left the
    /// record as it was: then nothing is written or announced. It leaves the spec and `updated_at`
    /// of the layer alone.
    ///
    /// Such an edit is orthogonal to the structural writes that move a layer's version (the watcher
    /// refreshing its changes), so a write that lost such a race reads again and runs `edit`
    /// again on the fresh record, up to `NarrationLimits::write_attempts` times. Fails with
    /// `UnknownLayer`, with whatever `edit` refuses, and with `StaleVersion` once every attempt
    /// lost.
    pub(crate) fn write_aside<T>(
        &self,
        layer: &str,
        change: AppChange,
        edit: impl Fn(&LayerRecord) -> Result<(T, LayerRecord), Error>,
    ) -> Result<(T, LayerRecord), Error> {
        let mut attempt = 1;
        loop {
            let record = self.record(layer)?;
            let (out, edited) = edit(&record)?;
            if edited == record {
                return Ok((out, record));
            }
            match self.store.put(edited) {
                Ok(stored) => {
                    self.emit(Some(&stored), change);
                    return Ok((out, stored));
                }
                Err(Error::StaleVersion { .. } | Error::RefMovedUnderVersion { .. })
                    if attempt < self.config.narration.write_attempts =>
                {
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn narration_view(&self, record: &LayerRecord) -> Result<NarrationView, Error> {
        let base = self.base();
        let anchored_on_elements =
            record.narration.annotations.iter().any(|annotation| annotation.anchor != Anchor::Layer);
        // Materializing the branch costs a compose over every change; layer-level notes need none.
        let branch = anchored_on_elements.then(|| Self::branch_model(&base, record));
        let current = changes_digest(&record.changes)?;
        let description = record
            .narration
            .description
            .clone()
            .map(|description| DescriptionView { stale: description.changes_digest != current, description });
        let mut annotations: Vec<AnnotationView> = record
            .narration
            .annotations
            .iter()
            .map(|annotation| AnnotationView {
                orphaned: !anchor_resolves(&annotation.anchor, &base, branch.as_ref()),
                annotation: annotation.clone(),
            })
            .collect();
        annotations.sort_by(|a, b| {
            (a.annotation.created_at, &a.annotation.id).cmp(&(b.annotation.created_at, &b.annotation.id))
        });
        Ok(NarrationView { description, annotations })
    }

    /// The layer's description and annotations, with each description's staleness and each
    /// annotation's orphaning worked out against the current base. Fails with `UnknownLayer`.
    pub fn narration(&self, layer: &str) -> Result<NarrationView, Error> {
        self.narration_view(&self.record(layer)?)
    }

    /// Sets the layer's description, replacing the last one, and remembers the layer's changes of
    /// this moment so `narration` can tell when the description no longer matches them. The same
    /// text by the same author on a description that is not stale changes nothing. Fails with
    /// `UnknownLayer`, with the text and author refusals of `NarrationLimits`, and with
    /// `StaleVersion` when the layer was written meanwhile and stayed so through every retry.
    pub fn set_layer_description(&self, layer: &str, text: &str, author: &str) -> Result<NarrationView, Error> {
        let limits = &self.config.narration;
        limits.check_description(text)?;
        limits.check_author(author)?;
        let (_, stored) = self.write_narration(layer, |record, narration| {
            let digest = changes_digest(&record.changes)?;
            let unchanged = narration
                .description
                .as_ref()
                .is_some_and(|d| d.text == text && d.author == author && d.changes_digest == digest);
            if !unchanged {
                narration.description = Some(Description::new(text, author, self.clock.now_millis(), digest, limits)?);
            }
            Ok(())
        })?;
        self.narration_view(&stored)
    }

    /// Adds an open annotation. Fails with the text and author refusals of `NarrationLimits`,
    /// `UnknownLayer`, `TooManyAnnotations` at `max_annotations_per_layer`, `UnknownAnchor` when a
    /// node or edge anchor names an element of neither the base nor the layer's branch (an anchor
    /// can only become orphaned later, when the model moves), and `StaleVersion` when the layer
    /// was written meanwhile and stayed so through every retry.
    pub fn annotate(&self, layer: &str, new: NewAnnotation) -> Result<Annotation, Error> {
        let limits = &self.config.narration;
        limits.check_annotation(&new.text)?;
        limits.check_author(&new.author)?;
        let id = self.next_id()?;
        let (annotation, _) = self.write_narration(layer, |record, narration| {
            if narration.annotations.len() >= limits.max_annotations_per_layer {
                return Err(Error::TooManyAnnotations {
                    layer: record.name.clone(),
                    limit: limits.max_annotations_per_layer,
                });
            }
            let base = self.base();
            if !anchor_resolves(&new.anchor, &base, Some(&Self::branch_model(&base, record))) {
                return Err(Error::UnknownAnchor { layer: record.name.clone(), anchor: new.anchor.clone() });
            }
            let annotation = Annotation::new(id.clone(), new.clone(), self.clock.now_millis(), limits)?;
            narration.annotations.push(annotation.clone());
            Ok(annotation)
        })?;
        Ok(annotation)
    }

    /// Resolves, dismisses or reopens an annotation and returns it as changed, recording `author`
    /// as who changed its status. Setting the status it already has changes nothing. Fails with
    /// `UnknownLayer`, `UnknownAnnotation`, the author refusals of `NarrationLimits` and
    /// `StaleVersion` when the layer was written meanwhile and stayed so through every retry.
    pub fn set_annotation_status(
        &self,
        layer: &str,
        id: &Id,
        status: AnnotationStatus,
        author: &str,
    ) -> Result<Annotation, Error> {
        self.config.narration.check_author(author)?;
        let (annotation, _) = self.write_narration(layer, |record, narration| {
            let annotation = narration
                .annotations
                .iter_mut()
                .find(|annotation| annotation.id == *id)
                .ok_or_else(|| Error::UnknownAnnotation { layer: record.name.clone(), id: id.clone() })?;
            if annotation.status != status {
                annotation.status = status;
                annotation.status_by = Some(author.to_owned());
                annotation.updated_at = self.clock.now_millis();
            }
            Ok(annotation.clone())
        })?;
        Ok(annotation)
    }

    /// The limits narration written through this app is held to.
    pub fn narration_limits(&self) -> NarrationLimits {
        self.config.narration
    }

    /// Records an agent's plain-language summary of what the change between the commits of `pair`
    /// does to each node named, replacing what a node had for that change. All or nothing: a blank,
    /// too long or control-character summary fails with the narration errors and stores none.
    /// Returns how many were written.
    pub fn set_change_summaries(&self, pair: CommitPair, summaries: Vec<(Id, String)>) -> Result<usize, Error> {
        // A poisoned lock still holds whole maps: every write replaces entries in one step.
        let count = self.summaries.write().unwrap_or_else(PoisonError::into_inner).set(pair, summaries)?;
        self.emit(None, AppChange::ChangeSummariesSet);
        Ok(count)
    }

    /// The summaries written for the change between the commits of `pair`, by node.
    pub fn change_summaries(&self, pair: &CommitPair) -> BTreeMap<Id, String> {
        self.summaries.read().unwrap_or_else(PoisonError::into_inner).get(pair)
    }

    /// A copy of the code-element id map.
    pub fn id_map(&self) -> IdMap {
        self.extraction.read().unwrap_or_else(PoisonError::into_inner).ids.clone()
    }

    /// Takes the outcome of a reconciliation: adds its review items to the queue (known items keep
    /// their decisions) and replaces the id map. Fails with `Extract` when the id map holds one
    /// id twice or a review id collides with a different proposal; nothing changes then.
    pub fn record_reconcile(&self, reconciled: Reconciled) -> Result<(), Error> {
        reconciled.ids.validate()?;
        let mut state = self.extraction.write().unwrap_or_else(PoisonError::into_inner);
        let mut review = state.review.clone();
        review.absorb(reconciled.review)?;
        *state = Extraction { ids: reconciled.ids, review };
        drop(state);
        self.emit(None, AppChange::ReviewChanged);
        Ok(())
    }

    /// Every review item, undecided ones first, each group in queue order (best score first).
    pub fn review_items(&self) -> Vec<ReviewItem> {
        let state = self.extraction.read().unwrap_or_else(PoisonError::into_inner);
        let (pending, decided): (Vec<_>, Vec<_>) =
            state.review.items.iter().cloned().partition(|i| i.decision.is_none());
        pending.into_iter().chain(decided).collect()
    }

    /// Records a human decision on one review item and returns the item as decided. A rejected
    /// rename mints its replacement id from the app's own generator. Fails with `Extract`
    /// (unknown item, already decided, bad candidate, stale item, taken candidate) and then
    /// changes nothing.
    pub fn decide_review(&self, item_id: &str, decision: Decision) -> Result<ReviewItem, Error> {
        let mut state = self.extraction.write().unwrap_or_else(PoisonError::into_inner);
        let Extraction { ids, review } = &mut *state;
        apply_decision(review, ids, item_id, decision, &mut AppIds(&self.ids))?;
        let decided =
            review.get(item_id).cloned().ok_or_else(|| cel_extract::Error::UnknownReviewItem(item_id.to_owned()))?;
        drop(state);
        self.emit(None, AppChange::ReviewChanged);
        Ok(decided)
    }
}

/// Whether `anchor` names something drawn for the layer: the layer itself, or an element of the
/// base or of the layer's branch. An element the layer removes is still in the base.
/// `branch` is the layer's own model; it is `None` only when no annotation is anchored on an element.
fn anchor_resolves(anchor: &Anchor, base: &Model, branch: Option<&Model>) -> bool {
    match anchor {
        Anchor::Layer => true,
        Anchor::Node(id) => base.nodes.contains_key(id) || branch.is_some_and(|b| b.nodes.contains_key(id)),
        Anchor::Edge(id) => base.edges.contains_key(id) || branch.is_some_and(|b| b.edges.contains_key(id)),
    }
}

fn empty_cel() -> Cel {
    Cel { manifest: None, guide: None, model: Model::new(), rules: BTreeMap::new() }
}
