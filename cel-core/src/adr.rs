//! Architecture decision records (ADRs): long-term decisions about how the system works, kept in
//! the model as nodes of kind `adr`.
//!
//! The node's `contract` is the decision, its `notes` the reasoning, and its props the rest. Edges
//! give the record its place: `constrains` to what it governs, `supersedes` to the record it
//! replaces, `relates` to a record worth reading with it. That a record is superseded is never
//! stored on it: it follows from the edges, so the history and the current decision cannot
//! disagree.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::check::{CONSTRAINS_EDGE, PROP_CHECK, PROP_SEVERITY};
use crate::error::Error;
use crate::manifest::{IdRules, slug_id};
use crate::ops::Op;
use crate::rules::{CHECK_MANUAL, Check, RuleName, RuleSeverity};
use crate::schema::{Edge, Id, Kind, Model, Node};

/// Node kind of a decision record. Part of the format: a manifest need not declare it.
pub const ADR_KIND: &str = "adr";
/// Edge kind from a record to the older record it replaces.
pub const SUPERSEDES_EDGE: &str = "supersedes";
/// Edge kind between two records worth reading together.
pub const RELATES_EDGE: &str = "relates";
/// Prop holding the recorded status: `proposed`, `accepted` or `rejected`.
pub const PROP_STATUS: &str = "status";
/// Prop holding the UTC day the decision was made, as `YYYY-MM-DD`.
pub const PROP_DECIDED: &str = "decided";
const PROP_CONSIDERATIONS: &str = "considerations";
const PROP_ASSUMPTIONS: &str = "assumptions";
const PROP_CONSTRAINTS: &str = "constraints";
/// Id prefix of records and their edges.
const ADR_PREFIX: &str = "adr";
const MILLIS_PER_DAY: u64 = 86_400_000;

/// What an author can record about a decision. `superseded` is not among them; see [`AdrStatus`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum RecordedStatus {
    /// Under discussion: it does not bind yet.
    Proposed,
    #[default]
    Accepted,
    /// Considered and turned down; kept so the question is not reopened without its history.
    Rejected,
}

impl RecordedStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
        }
    }
}

impl FromStr for RecordedStatus {
    type Err = Error;

    fn from_str(raw: &str) -> Result<Self, Error> {
        [Self::Proposed, Self::Accepted, Self::Rejected]
            .into_iter()
            .find(|status| status.as_str() == raw)
            .ok_or_else(|| Error::InvalidAdr(format!("status {raw:?} must be proposed, accepted or rejected")))
    }
}

impl fmt::Display for RecordedStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where a record stands in its model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AdrStatus {
    Proposed,
    Accepted,
    Rejected,
    /// An accepted record supersedes it: history, not guidance.
    Superseded,
}

impl AdrStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Superseded => "superseded",
        }
    }

    /// Whether the record is only history: superseded or rejected.
    pub fn is_retired(self) -> bool {
        matches!(self, Self::Rejected | Self::Superseded)
    }
}

/// A decision record as read from a model. Text the node lacks reads as empty; `check` reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Adr {
    pub id: Id,
    pub title: String,
    pub status: AdrStatus,
    pub decided: String,
    pub decision: String,
    pub reasoning: String,
    pub considerations: String,
    pub assumptions: String,
    pub constraints: String,
    /// `None` when the node carries no usable severity.
    pub severity: Option<RuleSeverity>,
    /// How the decision is verified: `rule:<name>`, `manual` or a description.
    pub check: String,
    /// The nodes it governs, with everything inside them. Empty: the whole system.
    pub governs: Vec<Id>,
    pub supersedes: Vec<Id>,
    /// The accepted records that directly replace this one.
    pub superseded_by: Vec<Id>,
    /// Related records, whichever side the edge was drawn from.
    pub relates: Vec<Id>,
}

/// Every decision record among `nodes`, by id. A missing or misspelled status reads as accepted:
/// a typo must not switch off the enforcement of a decision, and `check` reports it.
pub fn adrs(nodes: &BTreeMap<Id, Node>, edges: &BTreeMap<Id, Edge>) -> BTreeMap<Id, Adr> {
    let recorded: BTreeMap<&Id, RecordedStatus> = nodes
        .values()
        .filter(|node| node.kind.as_str() == ADR_KIND)
        .map(|node| {
            let status: Option<RecordedStatus> = node.props.get(PROP_STATUS).and_then(|raw| raw.parse().ok());
            (&node.id, status.unwrap_or_default())
        })
        .collect();
    let mut records: BTreeMap<Id, Adr> =
        recorded.iter().filter_map(|(id, status)| Some(((*id).clone(), read(nodes.get(*id)?, *status)))).collect();
    for edge in edges.values() {
        let accepted = recorded.get(&edge.from) == Some(&RecordedStatus::Accepted);
        let between_records = recorded.contains_key(&edge.from) && recorded.contains_key(&edge.to);
        match edge.kind.as_str() {
            CONSTRAINS_EDGE => link(&mut records, &edge.from, |adr| &mut adr.governs, &edge.to),
            SUPERSEDES_EDGE if between_records => {
                link(&mut records, &edge.from, |adr| &mut adr.supersedes, &edge.to);
                if accepted {
                    link(&mut records, &edge.to, |adr| &mut adr.superseded_by, &edge.from);
                }
            }
            RELATES_EDGE if between_records => {
                link(&mut records, &edge.from, |adr| &mut adr.relates, &edge.to);
                link(&mut records, &edge.to, |adr| &mut adr.relates, &edge.from);
            }
            _ => {}
        }
    }
    for adr in records.values_mut().filter(|adr| !adr.superseded_by.is_empty()) {
        adr.status = AdrStatus::Superseded;
    }
    records
}

fn read(node: &Node, status: RecordedStatus) -> Adr {
    let prop = |key: &str| node.props.get(key).cloned().unwrap_or_default();
    Adr {
        id: node.id.clone(),
        title: node.name.clone(),
        status: match status {
            RecordedStatus::Proposed => AdrStatus::Proposed,
            RecordedStatus::Accepted => AdrStatus::Accepted,
            RecordedStatus::Rejected => AdrStatus::Rejected,
        },
        decided: prop(PROP_DECIDED),
        decision: node.contract.clone(),
        reasoning: node.notes.clone(),
        considerations: prop(PROP_CONSIDERATIONS),
        assumptions: prop(PROP_ASSUMPTIONS),
        constraints: prop(PROP_CONSTRAINTS),
        severity: node.props.get(PROP_SEVERITY).and_then(|raw| raw.parse().ok()),
        check: prop(PROP_CHECK),
        governs: Vec::new(),
        supersedes: Vec::new(),
        superseded_by: Vec::new(),
        relates: Vec::new(),
    }
}

/// Adds `to` to one list of the record `at`, once.
fn link(records: &mut BTreeMap<Id, Adr>, at: &Id, list: fn(&mut Adr) -> &mut Vec<Id>, to: &Id) {
    if let Some(adr) = records.get_mut(at) {
        let ids = list(adr);
        if !ids.contains(to) {
            ids.push(to.clone());
        }
    }
}

/// The records that now stand in place of `id`: the ends of the chains of records superseding it,
/// or `id` itself when nothing does. Empty for an unknown id and for a pure cycle.
pub fn current_adrs(records: &BTreeMap<Id, Adr>, id: &Id) -> Vec<Id> {
    walk(records, id, |adr| &adr.superseded_by).into_iter().filter(|at| records[at].superseded_by.is_empty()).collect()
}

/// Every older record `id` replaces, directly or through others, nearest first.
pub fn adr_history(records: &BTreeMap<Id, Adr>, id: &Id) -> Vec<Id> {
    walk(records, id, |adr| &adr.supersedes).into_iter().skip(1).collect()
}

/// `id` and what following `next` reaches, breadth first, each known record once.
fn walk(records: &BTreeMap<Id, Adr>, id: &Id, next: fn(&Adr) -> &Vec<Id>) -> Vec<Id> {
    let mut reached: Vec<Id> = Vec::new();
    let mut frontier = vec![id];
    while !frontier.is_empty() {
        let mut following = Vec::new();
        for at in frontier {
            if let Some(adr) = records.get(at).filter(|_| !reached.contains(at)) {
                reached.push(at.clone());
                following.extend(next(adr));
            }
        }
        frontier = following;
    }
    reached
}

impl Adr {
    /// Whether the record speaks about `node`: it governs the node or something around it, or it
    /// names nothing and so governs the whole system.
    pub fn applies_to(&self, model: &Model, node: &Id) -> bool {
        self.governs.is_empty() || self.governs.iter().any(|governed| model.is_ancestor_or_self(governed, node))
    }
}

/// A decision to record.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewAdr {
    /// Short name of the decision, e.g. `Services talk through the bus`. The id is derived from it.
    pub title: String,
    /// What was decided, stated so that later work can be held against it.
    pub decision: String,
    /// Why: the problem that forced a choice and what made this option win. Markdown.
    pub reasoning: String,
    /// The alternatives that were weighed, and why each lost.
    #[serde(default)]
    pub considerations: String,
    /// What was taken to be true; when one stops holding, the decision is due for another look.
    #[serde(default)]
    pub assumptions: String,
    /// Limits the decision had to respect: cost, deadlines, platforms, compatibility.
    #[serde(default)]
    pub constraints: String,
    /// `accepted` (default), `proposed` while still under discussion, or `rejected`.
    #[serde(default)]
    pub status: RecordedStatus,
    /// `must` (default) or `should`: how strictly the decision binds.
    #[serde(default = "must")]
    pub severity: RuleSeverity,
    /// Name of the architecture rule that checks the decision, if one does; its violations are
    /// then reported against this record.
    #[serde(default)]
    pub rule: Option<RuleName>,
    /// Ids of the nodes the decision governs, with everything inside them; empty for the whole system.
    #[serde(default)]
    pub governs: Vec<Id>,
    /// Ids of older records this one replaces. They stay in the model as history.
    #[serde(default)]
    pub supersedes: Vec<Id>,
    /// Ids of records to read together with this one.
    #[serde(default)]
    pub relates: Vec<Id>,
}

fn must() -> RuleSeverity {
    RuleSeverity::Must
}

impl NewAdr {
    /// The id the record gets and the ops that add it to `model`, dated by `now_millis` (Unix
    /// milliseconds). Fails with `InvalidAdr` for a blank title, decision or reasoning or a title
    /// no id can be made from, with `UnknownAdr` for a linked record that is not one, and with
    /// `UnknownNode` for a governed node the model lacks. Applying the ops fails when the title is taken.
    pub fn to_ops(&self, model: &Model, now_millis: u64, ids: &IdRules) -> Result<(Id, Vec<Op>), Error> {
        for (field, text) in [("title", &self.title), ("decision", &self.decision), ("reasoning", &self.reasoning)] {
            if text.trim().is_empty() {
                return Err(Error::InvalidAdr(format!("{field} must not be empty")));
            }
        }
        for linked in self.supersedes.iter().chain(&self.relates) {
            if model.nodes.get(linked).is_none_or(|node| node.kind.as_str() != ADR_KIND) {
                return Err(Error::UnknownAdr(linked.clone()));
            }
        }
        if let Some(missing) = self.governs.iter().find(|id| !model.nodes.contains_key(*id)) {
            return Err(Error::UnknownNode(missing.clone()));
        }
        let slug = |name: &str| slug_id(ADR_PREFIX, name, ids).map_err(|e| Error::InvalidAdr(e.to_string()));
        let id = slug(&self.title)?;
        if model.nodes.contains_key(&id) {
            let title = &self.title;
            return Err(Error::InvalidAdr(format!(
                "{title:?} would get the id {id}, which is taken: give the new record its own title"
            )));
        }
        let check = self.rule.clone().map_or_else(|| CHECK_MANUAL.to_owned(), |rule| Check::Rule(rule).to_string());
        let mut props = BTreeMap::from([
            (PROP_STATUS.to_owned(), self.status.as_str().to_owned()),
            (PROP_DECIDED.to_owned(), utc_day(now_millis)),
            (PROP_SEVERITY.to_owned(), self.severity.to_string()),
            (PROP_CHECK.to_owned(), check),
        ]);
        for (key, text) in [
            (PROP_CONSIDERATIONS, &self.considerations),
            (PROP_ASSUMPTIONS, &self.assumptions),
            (PROP_CONSTRAINTS, &self.constraints),
        ] {
            if !text.trim().is_empty() {
                props.insert(key.to_owned(), text.clone());
            }
        }
        let node = Node {
            id: id.clone(),
            kind: Kind::new(ADR_KIND)?,
            name: self.title.trim().to_owned(),
            parent_id: None,
            tags: Vec::new(),
            contract: self.decision.clone(),
            code_refs: Vec::new(),
            notes: self.reasoning.clone(),
            props,
        };
        let mut ops = vec![Op::AddNode { node }];
        for (kind, targets) in
            [(CONSTRAINS_EDGE, &self.governs), (SUPERSEDES_EDGE, &self.supersedes), (RELATES_EDGE, &self.relates)]
        {
            for to in targets.iter().collect::<BTreeSet<_>>() {
                let edge = Edge {
                    id: slug(&format!("{} {kind} {to}", self.title))?,
                    from: id.clone(),
                    to: to.clone(),
                    kind: Kind::new(kind)?,
                    label: String::new(),
                };
                ops.push(Op::AddEdge { edge });
            }
        }
        Ok((id, ops))
    }
}

/// The UTC day holding `millis` (Unix milliseconds), as `YYYY-MM-DD`.
fn utc_day(millis: u64) -> String {
    let mut days = millis / MILLIS_PER_DAY;
    let mut year = 1970;
    while days >= days_in_year(year) {
        days -= days_in_year(year);
        year += 1;
    }
    let mut month = 1;
    while days >= days_in_month(year, month) {
        days -= days_in_month(year, month);
        month += 1;
    }
    format!("{year:04}-{month:02}-{:02}", days + 1)
}

fn is_leap(year: u64) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

fn days_in_year(year: u64) -> u64 {
    if is_leap(year) { 366 } else { 365 }
}

fn days_in_month(year: u64, month: u64) -> u64 {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Whether `raw` is a real calendar day written `YYYY-MM-DD`.
pub(crate) fn is_day(raw: &str) -> bool {
    let shaped = raw.len() == 10
        && raw
            .bytes()
            .enumerate()
            .all(|(at, byte)| if matches!(at, 4 | 7) { byte == b'-' } else { byte.is_ascii_digit() });
    if !shaped {
        return false;
    }
    let number = |range: std::ops::Range<usize>| raw[range].parse::<u64>().unwrap_or(0);
    let (year, month, day) = (number(0..4), number(5..7), number(8..10));
    (1..=12).contains(&month) && (1..=days_in_month(year, month)).contains(&day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::apply_ops;

    /// 2024-02-29T12:00:00Z.
    const LEAP_DAY: u64 = 1_709_208_000_000;

    fn id(raw: &str) -> Id {
        Id::new(raw).expect("id")
    }

    fn new_adr(title: &str) -> NewAdr {
        NewAdr {
            title: title.to_owned(),
            decision: "d".to_owned(),
            reasoning: "r".to_owned(),
            considerations: String::new(),
            assumptions: String::new(),
            constraints: String::new(),
            status: RecordedStatus::Accepted,
            severity: RuleSeverity::Must,
            rule: None,
            governs: Vec::new(),
            supersedes: Vec::new(),
            relates: Vec::new(),
        }
    }

    fn add(model: &Model, adr: &NewAdr) -> Model {
        let (_, ops) = adr.to_ops(model, LEAP_DAY, &IdRules::default()).expect("ops");
        apply_ops(model, &ops).expect("apply")
    }

    fn service(raw: &str, parent: Option<&str>) -> Node {
        Node {
            id: id(raw),
            kind: Kind::new("service").expect("kind"),
            name: raw.to_owned(),
            parent_id: parent.map(id),
            tags: Vec::new(),
            contract: String::new(),
            code_refs: Vec::new(),
            notes: String::new(),
            props: BTreeMap::new(),
        }
    }

    /// `adr-one` <- `adr-two` <- `adr-three`, each superseding the one before.
    fn chain(last: RecordedStatus) -> Model {
        let one = add(&Model::new(), &new_adr("One"));
        let two = add(&one, &NewAdr { supersedes: vec![id("adr-one")], ..new_adr("Two") });
        add(&two, &NewAdr { supersedes: vec![id("adr-two")], status: last, ..new_adr("Three") })
    }

    #[test]
    fn test_chain_keeps_history_and_points_at_the_latest() {
        let model = chain(RecordedStatus::Accepted);
        let records = adrs(&model.nodes, &model.edges);
        let status = |raw: &str| records[&id(raw)].status;
        assert_eq!(status("adr-one"), AdrStatus::Superseded);
        assert_eq!(status("adr-two"), AdrStatus::Superseded);
        assert_eq!(status("adr-three"), AdrStatus::Accepted);
        assert_eq!(current_adrs(&records, &id("adr-one")), [id("adr-three")]);
        assert_eq!(adr_history(&records, &id("adr-three")), [id("adr-two"), id("adr-one")]);
        assert_eq!(current_adrs(&records, &id("nope")), []);
    }

    #[test]
    fn test_only_an_accepted_record_supersedes() {
        for last in [RecordedStatus::Proposed, RecordedStatus::Rejected] {
            let model = chain(last);
            let records = adrs(&model.nodes, &model.edges);
            assert_eq!(records[&id("adr-two")].status, AdrStatus::Accepted, "{last:?}");
            assert_eq!(current_adrs(&records, &id("adr-one")), [id("adr-two")], "{last:?}");
        }
    }

    #[test]
    fn test_a_supersedes_cycle_ends() {
        let mut model = chain(RecordedStatus::Accepted);
        let back = Edge {
            id: id("back"),
            from: id("adr-one"),
            to: id("adr-three"),
            kind: Kind::new(SUPERSEDES_EDGE).expect("kind"),
            label: String::new(),
        };
        model.edges.insert(back.id.clone(), back);
        let records = adrs(&model.nodes, &model.edges);
        assert_eq!(current_adrs(&records, &id("adr-one")), []);
        assert_eq!(adr_history(&records, &id("adr-one")), [id("adr-three"), id("adr-two")]);
    }

    #[test]
    fn test_applies_to_what_is_inside_a_governed_node() {
        let mut model = Model::new();
        for node in [service("api", None), service("inner", Some("api")), service("other", None)] {
            model.nodes.insert(node.id.clone(), node);
        }
        let model = add(&model, &NewAdr { governs: vec![id("api"), id("api")], ..new_adr("Scoped") });
        let model = add(&model, &NewAdr { relates: vec![id("adr-scoped")], ..new_adr("Global") });
        let records = adrs(&model.nodes, &model.edges);
        let applies = |adr: &str, node: &str| records[&id(adr)].applies_to(&model, &id(node));
        assert!(applies("adr-scoped", "api") && applies("adr-scoped", "inner") && !applies("adr-scoped", "other"));
        assert!(applies("adr-global", "other"));
        assert_eq!(records[&id("adr-scoped")].relates, [id("adr-global")]);
    }

    #[test]
    fn test_to_ops_refuses_what_is_not_a_record() {
        let mut model = Model::new();
        model.nodes.insert(id("api"), service("api", None));
        let cases = [
            (NewAdr { title: " ".into(), ..new_adr("x") }, "title must not be empty"),
            (NewAdr { decision: String::new(), ..new_adr("x") }, "decision must not be empty"),
            (NewAdr { reasoning: "\n".into(), ..new_adr("x") }, "reasoning must not be empty"),
            (new_adr("\u{65e5}\u{672c}"), "invalid decision record"),
            (NewAdr { supersedes: vec![id("api")], ..new_adr("x") }, "no decision record api"),
            (NewAdr { relates: vec![id("gone")], ..new_adr("x") }, "no decision record gone"),
            (NewAdr { governs: vec![id("gone")], ..new_adr("x") }, "unknown node gone"),
        ];
        for (adr, want) in cases {
            let error = adr.to_ops(&model, 0, &IdRules::default()).expect_err(want).to_string();
            assert!(error.contains(want), "{error}");
        }
    }

    #[test]
    fn test_days() {
        let cases = [
            (0, "1970-01-01"),
            (MILLIS_PER_DAY - 1, "1970-01-01"),
            (LEAP_DAY, "2024-02-29"),
            (LEAP_DAY + MILLIS_PER_DAY, "2024-03-01"),
            (4_102_444_799_999, "2099-12-31"),
        ];
        for (millis, day) in cases {
            assert_eq!(utc_day(millis), day);
            assert!(is_day(day));
        }
        for bad in ["", "2023-02-29", "2024-13-01", "2024-1-01", "2024-01-00", "24-01-01x", "2024/01/01"] {
            assert!(!is_day(bad), "{bad}");
        }
    }
}
