use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::error::Error;
use crate::schema::Id;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StateKind {
    Atomic,
    Compound,
    Parallel,
    Final,
}

impl fmt::Display for StateKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            StateKind::Atomic => "atomic",
            StateKind::Compound => "compound",
            StateKind::Parallel => "parallel",
            StateKind::Final => "final",
        })
    }
}

/// What fires a transition.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Trigger {
    Event(String),
    Always,
    After(String),
    InvokeDone,
}

impl fmt::Display for Trigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Trigger::Event(name) => f.write_str(name),
            Trigger::Always => f.write_str("always"),
            Trigger::After(delay) => write!(f, "after:{delay}"),
            Trigger::InvokeDone => f.write_str("done:invoke"),
        }
    }
}

/// A transition. Its id is tool-generated and never edited, so changing the target, guard or
/// actions is a modification instead of a remove plus an add. Order within a state is the
/// priority order for `always` transitions, so reordering siblings is reported as
/// `TransitionField::Order`. Reordering child states is not a change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Transition {
    pub id: Id,
    pub trigger: Trigger,
    /// `None` is an internal transition: actions run and the state stays.
    pub target: Option<Id>,
    pub guard: Option<String>,
    pub actions: Vec<String>,
}

/// A state. Its id is tool-generated and never edited; `name` is only a label, so renaming or
/// moving a state leaves every transition that targets it untouched.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub id: Id,
    pub name: String,
    pub kind: StateKind,
    /// The direct child entered first. Required for compound states, forbidden otherwise.
    pub initial: Option<Id>,
    pub entry: Vec<String>,
    pub exit: Vec<String>,
    pub transitions: Vec<Transition>,
    pub states: Vec<State>,
}

/// A machine definition by name only: guards and actions are names, implementations live in code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Statechart {
    pub root: State,
}

/// Why a state is structurally wrong.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum StateFault {
    #[error("a {0} state cannot have child states")]
    ChildrenOnLeaf(StateKind),
    #[error("a {0} state needs at least one child state")]
    NoChildren(StateKind),
    #[error("a compound state needs an initial child")]
    MissingInitial,
    #[error("only a compound state has an initial child")]
    UnexpectedInitial,
    #[error("initial {0} is not a direct child")]
    InitialNotChild(Id),
    #[error("a final state cannot have transitions")]
    FinalWithTransitions,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlatState {
    pub id: Id,
    pub name: String,
    pub parent: Option<Id>,
    pub kind: StateKind,
    pub initial: Option<Id>,
    pub entry: Vec<String>,
    pub exit: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlatTransition {
    pub id: Id,
    pub source: Id,
    /// Index among the source state's transitions; its priority order.
    pub position: usize,
    pub trigger: Trigger,
    pub target: Option<Id>,
    pub guard: Option<String>,
    pub actions: Vec<String>,
}

/// A chart flattened and keyed by id, which is the form diffs run on. Building it is also where a
/// chart is validated, so a `Canonical` is always structurally sound.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Canonical {
    pub states: BTreeMap<Id, FlatState>,
    pub transitions: BTreeMap<Id, FlatTransition>,
}

impl Statechart {
    pub fn canonical(&self) -> Result<Canonical, Error> {
        let mut flat = Canonical::default();
        flatten(&self.root, None, &mut flat)?;
        for transition in flat.transitions.values() {
            if let Some(target) = &transition.target
                && !flat.states.contains_key(target)
            {
                return Err(Error::UnknownTarget { transition: transition.id.clone(), target: target.clone() });
            }
        }
        Ok(flat)
    }
}

fn flatten(state: &State, parent: Option<&Id>, flat: &mut Canonical) -> Result<(), Error> {
    let fault = |fault: StateFault| Error::InvalidState { state: state.id.clone(), fault };
    let has_children = !state.states.is_empty();
    match state.kind {
        StateKind::Atomic | StateKind::Final if has_children => {
            return Err(fault(StateFault::ChildrenOnLeaf(state.kind)));
        }
        StateKind::Compound | StateKind::Parallel if !has_children => {
            return Err(fault(StateFault::NoChildren(state.kind)));
        }
        _ => {}
    }
    if state.kind == StateKind::Final && !state.transitions.is_empty() {
        return Err(fault(StateFault::FinalWithTransitions));
    }
    match (&state.initial, state.kind) {
        (None, StateKind::Compound) => return Err(fault(StateFault::MissingInitial)),
        (Some(_), kind) if kind != StateKind::Compound => {
            return Err(fault(StateFault::UnexpectedInitial));
        }
        (Some(initial), _) if !state.states.iter().any(|child| &child.id == initial) => {
            return Err(fault(StateFault::InitialNotChild(initial.clone())));
        }
        _ => {}
    }

    let entry = FlatState {
        id: state.id.clone(),
        name: state.name.clone(),
        parent: parent.cloned(),
        kind: state.kind,
        initial: state.initial.clone(),
        entry: state.entry.clone(),
        exit: state.exit.clone(),
    };
    if flat.states.insert(state.id.clone(), entry).is_some() {
        return Err(Error::DuplicateStateId(state.id.clone()));
    }
    for (position, transition) in state.transitions.iter().enumerate() {
        let flat_transition = FlatTransition {
            id: transition.id.clone(),
            source: state.id.clone(),
            position,
            trigger: transition.trigger.clone(),
            target: transition.target.clone(),
            guard: transition.guard.clone(),
            actions: transition.actions.clone(),
        };
        if flat.transitions.insert(transition.id.clone(), flat_transition).is_some() {
            return Err(Error::DuplicateTransitionId(transition.id.clone()));
        }
    }
    for child in &state.states {
        flatten(child, Some(&state.id), flat)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StateField {
    Name,
    Parent,
    Kind,
    Initial,
    Entry,
    Exit,
}

impl fmt::Display for StateField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            StateField::Name => "name",
            StateField::Parent => "parent",
            StateField::Kind => "kind",
            StateField::Initial => "initial",
            StateField::Entry => "entry",
            StateField::Exit => "exit",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TransitionField {
    Source,
    Trigger,
    Target,
    Guard,
    Actions,
    /// Rank among the source state's transitions that exist both before and after.
    Order,
}

impl fmt::Display for TransitionField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TransitionField::Source => "source",
            TransitionField::Trigger => "trigger",
            TransitionField::Target => "target",
            TransitionField::Guard => "guard",
            TransitionField::Actions => "actions",
            TransitionField::Order => "order",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Modified<T, F> {
    pub before: T,
    pub after: T,
    /// The fields that differ, in declaration order.
    pub fields: Vec<F>,
}

/// Added, removed and modified items, each ordered by id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delta<T, F> {
    pub added: Vec<T>,
    pub removed: Vec<T>,
    pub modified: Vec<Modified<T, F>>,
}

impl<T, F> Delta<T, F> {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.modified.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChartDiff {
    pub states: Delta<FlatState, StateField>,
    pub transitions: Delta<FlatTransition, TransitionField>,
}

impl ChartDiff {
    pub fn is_empty(&self) -> bool {
        self.states.is_empty() && self.transitions.is_empty()
    }
}

fn delta<T: Clone + PartialEq, F>(
    before: &BTreeMap<Id, T>,
    after: &BTreeMap<Id, T>,
    changed_fields: impl Fn(&T, &T) -> Vec<F>,
) -> Delta<T, F> {
    let added = after.iter().filter(|(id, _)| !before.contains_key(*id)).map(|(_, v)| v.clone()).collect();
    let removed = before.iter().filter(|(id, _)| !after.contains_key(*id)).map(|(_, v)| v.clone()).collect();
    let modified = before
        .iter()
        .filter_map(|(id, old)| {
            let new = after.get(id)?;
            let fields = changed_fields(old, new);
            (!fields.is_empty()).then(|| Modified { before: old.clone(), after: new.clone(), fields })
        })
        .collect();
    Delta { added, removed, modified }
}

fn state_fields(a: &FlatState, b: &FlatState) -> Vec<StateField> {
    let checks = [
        (a.name != b.name, StateField::Name),
        (a.parent != b.parent, StateField::Parent),
        (a.kind != b.kind, StateField::Kind),
        (a.initial != b.initial, StateField::Initial),
        (a.entry != b.entry, StateField::Entry),
        (a.exit != b.exit, StateField::Exit),
    ];
    checks.into_iter().filter(|(differs, _)| *differs).map(|(_, field)| field).collect()
}

fn transition_fields(a: &FlatTransition, b: &FlatTransition) -> Vec<TransitionField> {
    let checks = [
        (a.source != b.source, TransitionField::Source),
        (a.trigger != b.trigger, TransitionField::Trigger),
        (a.target != b.target, TransitionField::Target),
        (a.guard != b.guard, TransitionField::Guard),
        (a.actions != b.actions, TransitionField::Actions),
    ];
    checks.into_iter().filter(|(differs, _)| *differs).map(|(_, field)| field).collect()
}

/// Ids of transitions that keep their source state but change rank among the siblings present on
/// both sides. Adding or removing a sibling shifts no one's rank, so it is not a reorder.
fn reordered_transitions(before: &Canonical, after: &Canonical) -> BTreeSet<Id> {
    let ranks = |canonical: &Canonical| -> BTreeMap<Id, usize> {
        let mut per_source: BTreeMap<&Id, Vec<&FlatTransition>> = BTreeMap::new();
        for t in canonical.transitions.values() {
            let kept_in_place = match (before.transitions.get(&t.id), after.transitions.get(&t.id)) {
                (Some(b), Some(a)) => b.source == a.source,
                _ => false,
            };
            if kept_in_place {
                per_source.entry(&t.source).or_default().push(t);
            }
        }
        let mut ranks = BTreeMap::new();
        for siblings in per_source.values_mut() {
            siblings.sort_by_key(|t| t.position);
            ranks.extend(siblings.iter().enumerate().map(|(rank, t)| (t.id.clone(), rank)));
        }
        ranks
    };
    let (rank_before, rank_after) = (ranks(before), ranks(after));
    rank_before.into_iter().filter(|(id, rank)| rank_after.get(id) != Some(rank)).map(|(id, _)| id).collect()
}

pub fn diff_canonical(before: &Canonical, after: &Canonical) -> ChartDiff {
    let mut transitions = delta(&before.transitions, &after.transitions, transition_fields);
    for id in reordered_transitions(before, after) {
        match transitions.modified.iter_mut().find(|m| m.after.id == id) {
            Some(modified) => modified.fields.push(TransitionField::Order),
            None => {
                if let (Some(old), Some(new)) = (before.transitions.get(&id), after.transitions.get(&id)) {
                    transitions.modified.push(Modified {
                        before: old.clone(),
                        after: new.clone(),
                        fields: vec![TransitionField::Order],
                    });
                }
            }
        }
    }
    transitions.modified.sort_by(|a, b| a.after.id.cmp(&b.after.id));
    ChartDiff { states: delta(&before.states, &after.states, state_fields), transitions }
}

/// Structural diff of two charts, matched by state and transition id. Fails if either chart is
/// structurally invalid.
pub fn diff_charts(before: &Statechart, after: &Statechart) -> Result<ChartDiff, Error> {
    Ok(diff_canonical(&before.canonical()?, &after.canonical()?))
}

/// A Markdown code span that survives backticks in `text`: the fence is one backtick longer than
/// the longest run inside, padded with spaces when the text starts or ends with a backtick.
fn code(text: &str) -> String {
    let (mut longest, mut run) = (0, 0);
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat(longest + 1);
    let pad = if text.starts_with('`') || text.ends_with('`') { " " } else { "" };
    format!("{fence}{pad}{text}{pad}{fence}")
}

fn list(items: &[String]) -> String {
    if items.is_empty() { "(none)".to_owned() } else { items.iter().map(|i| code(i)).collect::<Vec<_>>().join(", ") }
}

/// Deterministic Markdown task skeleton for a chart change: every section is always present and
/// ordered by id, so the same change always yields the same text.
pub fn spec_skeleton(title: &str, before: &Statechart, after: &Statechart) -> Result<String, Error> {
    let (before_flat, after_flat) = (before.canonical()?, after.canonical()?);
    let diff = diff_canonical(&before_flat, &after_flat);
    let name_of = |id: &Id| -> String {
        let state = after_flat.states.get(id).or_else(|| before_flat.states.get(id));
        code(state.map_or(id.as_str(), |s| s.name.as_str()))
    };
    let transition_line = |t: &FlatTransition| -> String {
        let target = t.target.as_ref().map_or_else(|| code("(internal)"), name_of);
        let guard = t.guard.as_ref().map_or_else(String::new, |g| format!(" [guard {}]", code(g)));
        let actions = if t.actions.is_empty() { String::new() } else { format!(" / {}", list(&t.actions)) };
        format!("{} --{}--> {target}{guard}{actions}", name_of(&t.source), t.trigger)
    };
    let fields = |names: Vec<String>| list(&names);

    let mut out: Vec<String> = vec![format!("# Implementation spec: {title}"), String::new()];
    let mut section = |heading: &str, lines: Vec<String>| {
        out.push(format!("## {heading}"));
        out.push(String::new());
        if lines.is_empty() {
            out.push("_none_".to_owned());
        } else {
            out.extend(lines);
        }
        out.push(String::new());
    };

    section(
        "Added states",
        diff.states
            .added
            .iter()
            .map(|s| {
                format!(
                    "- [ ] {} ({}, id {}): entry {}; exit {}",
                    code(&s.name),
                    s.kind,
                    code(s.id.as_str()),
                    list(&s.entry),
                    list(&s.exit)
                )
            })
            .collect(),
    );
    section(
        "Removed states",
        diff.states
            .removed
            .iter()
            .map(|s| format!("- [ ] {}: remove and migrate inbound transitions", code(&s.name)))
            .collect(),
    );
    section(
        "Modified states",
        diff.states
            .modified
            .iter()
            .map(|m| {
                let changed = fields(m.fields.iter().map(ToString::to_string).collect());
                format!("- [ ] {}: changed {changed}", code(&m.after.name))
            })
            .collect(),
    );
    section(
        "Added transitions",
        diff.transitions.added.iter().map(|t| format!("- [ ] {}", transition_line(t))).collect(),
    );
    section(
        "Removed transitions",
        diff.transitions.removed.iter().map(|t| format!("- [ ] {}", transition_line(t))).collect(),
    );
    section(
        "Modified transitions",
        diff.transitions
            .modified
            .iter()
            .map(|m| {
                let changed = fields(m.fields.iter().map(ToString::to_string).collect());
                format!("- [ ] {} (changed {changed})", transition_line(&m.after))
            })
            .collect(),
    );
    let guards: BTreeSet<&String> = diff
        .transitions
        .added
        .iter()
        .chain(diff.transitions.modified.iter().map(|m| &m.after))
        .filter_map(|t| t.guard.as_ref())
        .collect();
    section("Guards to implement or review", guards.into_iter().map(|g| format!("- [ ] {}", code(g))).collect());
    Ok(out.join("\n"))
}
