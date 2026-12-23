//! Pure model rules: how a model measures up against its manifest. Findings are advice for a
//! curator; nothing here changes or rejects a model.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use serde::{Serialize, Serializer};

use crate::adr::{
    ADR_KIND, PROP_DECIDED, PROP_STATUS, RELATES_EDGE, RecordedStatus, SUPERSEDES_EDGE, adr_history, adrs, is_day,
};
use crate::error::Error;
use crate::manifest::Manifest;
use crate::rules::{RuleDef, RuleName};
use crate::schema::{Id, Model, Node, Ref};

/// Node kind that records a rule the code must keep.
pub const INVARIANT_KIND: &str = "invariant";
/// Edge kind from an invariant or a decision record to what it governs.
pub const CONSTRAINS_EDGE: &str = "constrains";
/// Invariant prop naming where the rule is written down, as `file#heading`.
pub const PROP_SOURCE: &str = "source";
/// Invariant prop naming the codebase that `PROP_SOURCE` is in, as a code ref does.
pub const PROP_SOURCE_CODEBASE: &str = "source_codebase";
/// Invariant and decision record prop saying how strictly the rule binds: `must` or `should`.
pub const PROP_SEVERITY: &str = "severity";
/// Invariant and decision record prop saying how the rule is verified: `manual` or a short description. Free text;
/// `check` does not read it.
pub const PROP_CHECK: &str = "check";
pub const SEVERITY_MUST: &str = "must";
pub const SEVERITY_SHOULD: &str = "should";

const AREA_TAG_PREFIX: &str = "area:";
const LEVEL_TAG_PREFIX: &str = "level:";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Severity {
    Error,
    Warning,
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
        })
    }
}

/// Declares `Rule` with its kebab-case names in one list, so the enum, `Rule::ALL`, `as_str`
/// and `FromStr` cannot disagree.
macro_rules! rules {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        /// The closed set of model rules, spelled in kebab-case on every surface.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum Rule {
            $($variant),+
        }

        impl Rule {
            pub const ALL: [Rule; [$(Rule::$variant),+].len()] = [$(Rule::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $(Rule::$variant => $name),+
                }
            }
        }
    };
}

rules! {
    UnknownNodeKind => "unknown-node-kind",
    UnknownEdgeKind => "unknown-edge-kind",
    UnknownArea => "unknown-area",
    UnknownLevel => "unknown-level",
    MultipleAreas => "multiple-areas",
    ContainerTooSmall => "container-too-small",
    ContainerTooLarge => "container-too-large",
    Orphan => "orphan",
    InvariantMissingSource => "invariant-missing-source",
    InvariantBadSeverity => "invariant-bad-severity",
    InvariantUnconstrained => "invariant-unconstrained",
    ConstrainsFromNonInvariant => "constrains-from-non-invariant",
    UnknownCodebase => "unknown-codebase",
    MissingCodebase => "missing-codebase",
    AdrIncomplete => "adr-incomplete",
    AdrBadStatus => "adr-bad-status",
    AdrBadLink => "adr-bad-link",
    AdrSupersedesCycle => "adr-supersedes-cycle",
}

impl Serialize for Rule {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Rule {
    type Err = Error;

    fn from_str(raw: &str) -> Result<Self, Error> {
        Rule::ALL.into_iter().find(|rule| rule.as_str() == raw).ok_or_else(|| Error::UnknownRule(raw.to_owned()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub rule: Rule,
    pub severity: Severity,
    /// The element the finding is about, written as `node:<id>` or `edge:<id>` on the wire.
    #[serde(serialize_with = "subject_as_text")]
    pub subject: Option<Ref>,
    pub message: String,
}

fn subject_as_text<S: Serializer>(subject: &Option<Ref>, serializer: S) -> Result<S::Ok, S::Error> {
    match subject {
        Some(reference) => serializer.serialize_some(&reference.to_string()),
        None => serializer.serialize_none(),
    }
}

/// Runs every rule over `model` and returns the findings sorted by subject, rule and message,
/// so the same model always yields the same list.
pub fn check(manifest: &Manifest, model: &Model) -> Vec<Finding> {
    let vocabulary = manifest.vocabulary();
    // Decision records belong to the format, so a model may hold them whatever its manifest declares.
    let node_kinds: BTreeSet<&str> = vocabulary.node_kinds.iter().map(|k| k.name.as_str()).chain([ADR_KIND]).collect();
    let edge_kinds: BTreeSet<&str> = vocabulary
        .edge_kinds
        .iter()
        .map(|k| k.name.as_str())
        .chain([CONSTRAINS_EDGE, SUPERSEDES_EDGE, RELATES_EDGE])
        .collect();
    let areas: BTreeSet<&str> = vocabulary.areas.iter().map(|a| a.name.as_str()).collect();
    let depths: BTreeSet<u32> = vocabulary.levels.iter().map(|l| l.depth).collect();

    let mut children: BTreeMap<&Id, usize> = BTreeMap::new();
    for parent in model.nodes.values().filter_map(|n| n.parent_id.as_ref()) {
        *children.entry(parent).or_default() += 1;
    }
    let touched_by_edge: BTreeSet<&Id> = model.edges.values().flat_map(|e| [&e.from, &e.to]).collect();
    let constrainers: BTreeSet<&Id> =
        model.edges.values().filter(|e| e.kind.as_str() == CONSTRAINS_EDGE).map(|e| &e.from).collect();

    let mut findings = Vec::new();
    let mut report = |rule: Rule, severity: Severity, subject: Ref, message: String| {
        findings.push(Finding { rule, severity, subject: Some(subject), message });
    };

    for node in model.nodes.values() {
        let subject = || Ref::Node(node.id.clone());
        if !node_kinds.contains(node.kind.as_str()) {
            report(
                Rule::UnknownNodeKind,
                Severity::Error,
                subject(),
                format!("kind {:?} is not declared", node.kind.as_str()),
            );
        }
        let tagged_areas: BTreeSet<&str> = node.tags.iter().filter_map(|t| t.strip_prefix(AREA_TAG_PREFIX)).collect();
        let tagged_levels: BTreeSet<&str> = node.tags.iter().filter_map(|t| t.strip_prefix(LEVEL_TAG_PREFIX)).collect();
        for area in tagged_areas.iter().filter(|area| !areas.contains(*area)) {
            report(Rule::UnknownArea, Severity::Error, subject(), format!("area {area:?} is not declared"));
        }
        if tagged_areas.len() > 1 {
            let names: Vec<&str> = tagged_areas.iter().copied().collect();
            report(
                Rule::MultipleAreas,
                Severity::Error,
                subject(),
                format!("tagged with several areas: {}", names.join(", ")),
            );
        }
        for level in tagged_levels.iter().filter(|level| !is_declared_depth(level, &depths)) {
            report(Rule::UnknownLevel, Severity::Error, subject(), format!("level {level:?} is not declared"));
        }
        for code_ref in &node.code_refs {
            if let Some((rule, problem)) = codebase_problem(manifest, code_ref.codebase.as_deref()) {
                report(rule, Severity::Error, subject(), format!("code ref {} {problem}", code_ref.path));
            }
        }
        let child_count = children.get(&node.id).copied().unwrap_or(0);
        let (min, max) = (manifest.conventions().min_children as usize, manifest.conventions().max_children as usize);
        if child_count > 0 && child_count < min {
            report(
                Rule::ContainerTooSmall,
                Severity::Error,
                subject(),
                format!("{child_count} children, at least {min} expected"),
            );
        }
        if child_count > max {
            report(
                Rule::ContainerTooLarge,
                Severity::Error,
                subject(),
                format!("{child_count} children, at most {max} expected"),
            );
        }
        let is_adr = node.kind.as_str() == ADR_KIND;
        // A record that governs the whole system stands alone on purpose.
        if !is_adr && node.parent_id.is_none() && child_count == 0 && !touched_by_edge.contains(&node.id) {
            report(Rule::Orphan, Severity::Warning, subject(), "no parent, children or edges".to_owned());
        }
        if node.kind.as_str() == INVARIANT_KIND {
            check_invariant(node, constrainers.contains(&node.id), &mut report);
            let codebase = node.props.get(PROP_SOURCE_CODEBASE).map(String::as_str);
            if let Some((rule, problem)) = codebase_problem(manifest, codebase) {
                report(rule, Severity::Error, subject(), format!("source {problem}"));
            }
        }
        if is_adr {
            check_adr(node, &mut report);
        }
    }

    for edge in model.edges.values() {
        let kind_of = |id: &Id| model.nodes.get(id).map(|node| node.kind.as_str());
        let starts_at_other_kind = kind_of(&edge.from).is_some_and(|kind| ![INVARIANT_KIND, ADR_KIND].contains(&kind));
        if edge.kind.as_str() == CONSTRAINS_EDGE && starts_at_other_kind {
            report(
                Rule::ConstrainsFromNonInvariant,
                Severity::Error,
                Ref::Edge(edge.id.clone()),
                format!("{CONSTRAINS_EDGE} must start at an {INVARIANT_KIND} or {ADR_KIND}, not at {}", edge.from),
            );
        }
        let record_ends = [&edge.from, &edge.to].into_iter().filter(|end| kind_of(end) == Some(ADR_KIND)).count();
        // A project may declare an edge kind of the same name for its own nodes.
        let own_kind = record_ends == 0 && vocabulary.edge_kinds.iter().any(|k| k.name.as_str() == edge.kind.as_str());
        if [SUPERSEDES_EDGE, RELATES_EDGE].contains(&edge.kind.as_str()) && record_ends < 2 && !own_kind {
            report(
                Rule::AdrBadLink,
                Severity::Error,
                Ref::Edge(edge.id.clone()),
                format!("{} must join two {ADR_KIND} nodes", edge.kind.as_str()),
            );
        }
        if !edge_kinds.contains(edge.kind.as_str()) {
            report(
                Rule::UnknownEdgeKind,
                Severity::Error,
                Ref::Edge(edge.id.clone()),
                format!("kind {:?} is not declared", edge.kind.as_str()),
            );
        }
    }

    let records = adrs(&model.nodes, &model.edges);
    for (id, adr) in &records {
        let replaces_itself = adr.supersedes.contains(id)
            || adr_history(&records, id).iter().any(|older| records[older].supersedes.contains(id));
        if replaces_itself {
            report(
                Rule::AdrSupersedesCycle,
                Severity::Error,
                Ref::Node(id.clone()),
                "supersedes itself through other records, so no decision is current".to_owned(),
            );
        }
    }

    findings.sort_by(|a, b| (&a.subject, a.rule, &a.message).cmp(&(&b.subject, b.rule, &b.message)));
    findings
}

/// What is wrong with a reference into `codebase`: it names one the manifest does not list, or
/// names none while there are several to choose from.
fn codebase_problem(manifest: &Manifest, codebase: Option<&str>) -> Option<(Rule, String)> {
    let listed = manifest.codebases();
    match codebase {
        Some(name) if listed.iter().all(|c| c.name != name) => {
            Some((Rule::UnknownCodebase, format!("names codebase {name:?}, which is not declared")))
        }
        None if listed.len() > 1 => {
            Some((Rule::MissingCodebase, "names no codebase, and the project has several".to_owned()))
        }
        _ => None,
    }
}

/// One finding per rule limited to a codebase the manifest does not list: it would read nothing.
pub fn check_rule_codebases(manifest: &Manifest, rules: &BTreeMap<RuleName, RuleDef>) -> Vec<Finding> {
    let unknown = |rule: &RuleDef| {
        let (kind, problem) = codebase_problem(manifest, Some(rule.codebase()?))?;
        let message = format!("rule {} {problem}", rule.name());
        Some(Finding { rule: kind, severity: Severity::Error, subject: None, message })
    };
    rules.values().filter_map(unknown).collect()
}

/// True when `tag_value` is the canonical spelling of a declared depth, so `03` is not `3`.
fn is_declared_depth(tag_value: &str, depths: &BTreeSet<u32>) -> bool {
    tag_value.parse::<u32>().is_ok_and(|depth| depths.contains(&depth) && depth.to_string() == tag_value)
}

fn check_invariant(node: &Node, constrains_something: bool, report: &mut impl FnMut(Rule, Severity, Ref, String)) {
    let subject = || Ref::Node(node.id.clone());
    if node.props.get(PROP_SOURCE).is_none_or(|source| source.trim().is_empty()) {
        report(
            Rule::InvariantMissingSource,
            Severity::Error,
            subject(),
            format!("prop {PROP_SOURCE:?} is missing or empty"),
        );
    }
    match node.props.get(PROP_SEVERITY).map(String::as_str) {
        Some(SEVERITY_MUST | SEVERITY_SHOULD) => {}
        Some(other) => report(
            Rule::InvariantBadSeverity,
            Severity::Error,
            subject(),
            format!("severity {other:?} must be {SEVERITY_MUST:?} or {SEVERITY_SHOULD:?}"),
        ),
        None => report(
            Rule::InvariantBadSeverity,
            Severity::Warning,
            subject(),
            format!("prop {PROP_SEVERITY:?} is missing"),
        ),
    }
    if !constrains_something {
        report(Rule::InvariantUnconstrained, Severity::Error, subject(), format!("no outgoing {CONSTRAINS_EDGE} edge"));
    }
}

fn check_adr(node: &Node, report: &mut impl FnMut(Rule, Severity, Ref, String)) {
    let prop = |key: &str| node.props.get(key).map(String::as_str);
    let mut missing = Vec::new();
    if node.contract.trim().is_empty() {
        missing.push("a decision (contract)".to_owned());
    }
    if node.notes.trim().is_empty() {
        missing.push("its reasoning (notes)".to_owned());
    }
    if !prop(PROP_DECIDED).is_some_and(is_day) {
        missing.push(format!("prop {PROP_DECIDED:?} as YYYY-MM-DD"));
    }
    if !matches!(prop(PROP_SEVERITY), Some(SEVERITY_MUST | SEVERITY_SHOULD)) {
        missing.push(format!("prop {PROP_SEVERITY:?} as {SEVERITY_MUST:?} or {SEVERITY_SHOULD:?}"));
    }
    if !missing.is_empty() {
        let message = format!("a decision record needs {}", missing.join(", "));
        report(Rule::AdrIncomplete, Severity::Error, Ref::Node(node.id.clone()), message);
    }
    if prop(PROP_STATUS).is_none_or(|raw| raw.parse::<RecordedStatus>().is_err()) {
        report(
            Rule::AdrBadStatus,
            Severity::Error,
            Ref::Node(node.id.clone()),
            format!("prop {PROP_STATUS:?} must be \"proposed\", \"accepted\" or \"rejected\"; read as accepted"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codebase::Codebase;
    use crate::manifest::{
        AreaDef, Conventions, EdgeKindDef, ExtractSettings, LevelDef, NodeKindDef, Project, Shape, Vocabulary,
    };
    use crate::rules::{EngineId, RuleSeverity, RuleSpec};
    use crate::schema::{CodeRef, Edge, Kind};

    fn id(raw: &str) -> Id {
        Id::new(raw).expect("test id")
    }

    fn manifest() -> Manifest {
        let node_kind =
            |name: &str| NodeKindDef { name: name.to_owned(), shape: Shape::Box, description: String::new() };
        let edge_kind = |name: &str| EdgeKindDef { name: name.to_owned(), description: String::new() };
        let vocabulary = Vocabulary {
            node_kinds: vec![node_kind("system"), node_kind("service"), node_kind(INVARIANT_KIND)],
            edge_kinds: vec![edge_kind("calls"), edge_kind(CONSTRAINS_EDGE)],
            areas: ["core", "other"]
                .map(|name| AreaDef { name: name.to_owned(), color: "#112233".to_owned(), description: String::new() })
                .to_vec(),
            levels: vec![LevelDef { depth: 0, name: "context".to_owned() }],
        };
        let conventions = Conventions { min_children: 2, max_children: 2, ..Conventions::default() };
        let project = Project { name: "p".to_owned(), description: String::new(), default_branch: None };
        Manifest::new(project, vocabulary, conventions, ExtractSettings::default()).expect("valid manifest")
    }

    fn node(raw: &str, kind: &str, parent: Option<&str>) -> Node {
        Node {
            id: id(raw),
            kind: Kind::new(kind).expect("kind"),
            name: raw.to_owned(),
            parent_id: parent.map(id),
            tags: Vec::new(),
            contract: String::new(),
            code_refs: Vec::new(),
            notes: String::new(),
            props: BTreeMap::new(),
        }
    }

    fn edge(raw: &str, from: &str, to: &str, kind: &str) -> Edge {
        Edge { id: id(raw), from: id(from), to: id(to), kind: Kind::new(kind).expect("kind"), label: String::new() }
    }

    fn clean_model() -> Model {
        let mut model = Model::new();
        let mut inv = node("inv", INVARIANT_KIND, None);
        inv.props.insert(PROP_SOURCE.to_owned(), "docs/rules.md#one".to_owned());
        inv.props.insert(PROP_SEVERITY.to_owned(), SEVERITY_MUST.to_owned());
        let mut a = node("a", "service", Some("sys"));
        a.tags = vec!["area:core".to_owned(), "level:0".to_owned()];
        for n in [node("sys", "system", None), a, node("b", "service", Some("sys")), inv] {
            model.nodes.insert(n.id.clone(), n);
        }
        for e in [edge("e1", "a", "b", "calls"), edge("e2", "inv", "a", CONSTRAINS_EDGE)] {
            model.edges.insert(e.id.clone(), e);
        }
        model
    }

    #[test]
    fn test_check_clean_model_has_no_findings() {
        assert_eq!(check(&manifest(), &clean_model()), Vec::new());
    }

    fn set_kind(model: &mut Model, node: &str, kind: &str) {
        model.nodes.get_mut(&id(node)).expect("node").kind = Kind::new(kind).expect("kind");
    }

    fn tag(model: &mut Model, node: &str, tag: &str) {
        model.nodes.get_mut(&id(node)).expect("node").tags.push(tag.to_owned());
    }

    fn set_prop(model: &mut Model, node: &str, key: &str, value: Option<&str>) {
        let props = &mut model.nodes.get_mut(&id(node)).expect("node").props;
        match value {
            Some(value) => props.insert(key.to_owned(), value.to_owned()),
            None => props.remove(key),
        };
    }

    fn node_ref(raw: &str) -> Ref {
        Ref::Node(id(raw))
    }

    #[test]
    fn test_check_rules_table() {
        use Rule::*;
        use Severity::{Error as E, Warning as W};
        type Mutate = fn(&mut Model);
        type Expected = Vec<(Rule, Severity, Ref)>;
        let cases: Vec<(&str, Mutate, Expected)> = vec![
            ("unknown node kind", |m| set_kind(m, "a", "widget"), vec![(UnknownNodeKind, E, node_ref("a"))]),
            (
                "unknown edge kind",
                |m| m.edges.get_mut(&id("e1")).expect("e1").kind = Kind::new("teleports").expect("kind"),
                vec![(UnknownEdgeKind, E, Ref::Edge(id("e1")))],
            ),
            ("unknown area", |m| tag(m, "b", "area:ghost"), vec![(UnknownArea, E, node_ref("b"))]),
            (
                "unknown area tagged twice is reported once",
                |m| {
                    tag(m, "b", "area:ghost");
                    tag(m, "b", "area:ghost");
                },
                vec![(UnknownArea, E, node_ref("b"))],
            ),
            ("repeated declared area is fine", |m| tag(m, "a", "area:core"), vec![]),
            ("two different areas", |m| tag(m, "a", "area:other"), vec![(MultipleAreas, E, node_ref("a"))]),
            ("unknown level (undeclared depth)", |m| tag(m, "b", "level:9"), vec![(UnknownLevel, E, node_ref("b"))]),
            ("unknown level (not a number)", |m| tag(m, "b", "level:top"), vec![(UnknownLevel, E, node_ref("b"))]),
            ("unknown level (not canonical)", |m| tag(m, "b", "level:00"), vec![(UnknownLevel, E, node_ref("b"))]),
            ("declared level", |m| tag(m, "b", "level:0"), vec![]),
            (
                "container too small",
                |m| {
                    m.nodes.remove(&id("b"));
                    m.edges.remove(&id("e1"));
                },
                vec![(ContainerTooSmall, E, node_ref("sys"))],
            ),
            (
                "container too large",
                |m| {
                    let extra = node("c", "service", Some("sys"));
                    m.nodes.insert(extra.id.clone(), extra);
                },
                vec![(ContainerTooLarge, E, node_ref("sys"))],
            ),
            (
                "orphan",
                |m| {
                    let lonely = node("lonely", "service", None);
                    m.nodes.insert(lonely.id.clone(), lonely);
                },
                vec![(Orphan, W, node_ref("lonely"))],
            ),
            (
                "invariant missing source",
                |m| set_prop(m, "inv", PROP_SOURCE, None),
                vec![(InvariantMissingSource, E, node_ref("inv"))],
            ),
            (
                "invariant blank source",
                |m| set_prop(m, "inv", PROP_SOURCE, Some("  ")),
                vec![(InvariantMissingSource, E, node_ref("inv"))],
            ),
            (
                "invariant bad severity",
                |m| set_prop(m, "inv", PROP_SEVERITY, Some("may")),
                vec![(InvariantBadSeverity, E, node_ref("inv"))],
            ),
            ("severity should is fine", |m| set_prop(m, "inv", PROP_SEVERITY, Some(SEVERITY_SHOULD)), vec![]),
            (
                "invariant missing severity is a warning",
                |m| set_prop(m, "inv", PROP_SEVERITY, None),
                vec![(InvariantBadSeverity, W, node_ref("inv"))],
            ),
            (
                "invariant unconstrained",
                |m| {
                    m.edges.remove(&id("e2"));
                    m.edges.insert(id("e3"), edge("e3", "a", "inv", "calls"));
                },
                vec![(InvariantUnconstrained, E, node_ref("inv"))],
            ),
            (
                "constrains from non-invariant",
                |m| m.edges.get_mut(&id("e1")).expect("e1").kind = Kind::new(CONSTRAINS_EDGE).expect("kind"),
                vec![(ConstrainsFromNonInvariant, E, Ref::Edge(id("e1")))],
            ),
        ];
        for (name, mutate, expected) in cases {
            let mut model = clean_model();
            mutate(&mut model);
            let found: Expected = check(&manifest(), &model)
                .into_iter()
                .map(|f| (f.rule, f.severity, f.subject.expect("every finding has a subject")))
                .collect();
            assert_eq!(found, expected, "{name}");
        }
    }

    #[test]
    fn test_check_adr_table() {
        use Rule::*;
        let adr = |raw: &str| {
            let mut record = node(raw, ADR_KIND, None);
            record.contract = "decision".to_owned();
            record.notes = "reasoning".to_owned();
            for (key, value) in
                [(PROP_STATUS, "accepted"), (PROP_DECIDED, "2024-02-29"), (PROP_SEVERITY, SEVERITY_MUST)]
            {
                record.props.insert(key.to_owned(), value.to_owned());
            }
            record
        };
        type Mutate = fn(&mut Model);
        type Case<'a> = (&'a str, Mutate, Vec<(Rule, Ref)>);
        let cases: Vec<Case> = vec![
            ("complete records, kinds undeclared", |_| {}, vec![]),
            (
                "no decision",
                |m| m.nodes.get_mut(&id("new")).expect("new").contract.clear(),
                vec![(AdrIncomplete, node_ref("new"))],
            ),
            (
                "bad day",
                |m| set_prop(m, "new", PROP_DECIDED, Some("yesterday")),
                vec![(AdrIncomplete, node_ref("new"))],
            ),
            ("no severity", |m| set_prop(m, "new", PROP_SEVERITY, None), vec![(AdrIncomplete, node_ref("new"))]),
            (
                "superseded is derived, not recorded",
                |m| set_prop(m, "old", PROP_STATUS, Some("superseded")),
                vec![(AdrBadStatus, node_ref("old"))],
            ),
            (
                "supersedes something else",
                |m| m.edges.get_mut(&id("s")).expect("s").to = id("a"),
                vec![(AdrBadLink, Ref::Edge(id("s")))],
            ),
            (
                "cycle",
                |m| {
                    m.edges.insert(id("back"), edge("back", "old", "new", SUPERSEDES_EDGE));
                },
                vec![(AdrSupersedesCycle, node_ref("new")), (AdrSupersedesCycle, node_ref("old"))],
            ),
        ];
        for (name, mutate, expected) in cases {
            let mut model = clean_model();
            for record in [adr("old"), adr("new"), adr("alone")] {
                model.nodes.insert(record.id.clone(), record);
            }
            for e in [edge("s", "new", "old", SUPERSEDES_EDGE), edge("c", "new", "a", CONSTRAINS_EDGE)] {
                model.edges.insert(e.id.clone(), e);
            }
            mutate(&mut model);
            let found: Vec<(Rule, Ref)> = check(&manifest(), &model)
                .into_iter()
                .map(|f| (f.rule, f.subject.expect("every finding has a subject")))
                .collect();
            assert_eq!(found, expected, "{name}");
        }
    }

    #[test]
    fn test_check_leaves_a_declared_edge_kind_named_relates_to_the_project() {
        let mut model = clean_model();
        model.edges.get_mut(&id("e1")).expect("e1").kind = Kind::new(RELATES_EDGE).expect("kind");
        let rules = |manifest: &Manifest| check(manifest, &model).into_iter().map(|f| f.rule).collect::<Vec<_>>();
        assert_eq!(rules(&manifest()), [Rule::AdrBadLink]);
        let mut wire = serde_json::to_value(manifest()).expect("json");
        let kinds = wire["vocabulary"]["edge_kinds"].as_array_mut().expect("kinds");
        kinds.push(serde_json::json!({"name": RELATES_EDGE, "description": "ours"}));
        assert_eq!(rules(&serde_json::from_value(wire).expect("manifest")), []);
    }

    #[test]
    fn test_check_orders_rules_on_one_subject_by_rule() {
        let mut model = clean_model();
        set_kind(&mut model, "b", "widget");
        tag(&mut model, "b", "area:ghost");
        tag(&mut model, "b", "level:9");
        let rules: Vec<Rule> = check(&manifest(), &model).into_iter().map(|f| f.rule).collect();
        assert_eq!(rules, [Rule::UnknownNodeKind, Rule::UnknownArea, Rule::UnknownLevel]);
    }

    #[test]
    fn test_finding_serializes_with_kebab_case_names_and_text_subject() {
        let finding = Finding {
            rule: Rule::InvariantBadSeverity,
            severity: Severity::Warning,
            subject: Some(node_ref("inv")),
            message: "m".to_owned(),
        };
        let json = serde_json::to_value(&finding).expect("json");
        assert_eq!(
            json,
            serde_json::json!({"rule": "invariant-bad-severity", "severity": "warning", "subject": "node:inv", "message": "m"})
        );
        assert_eq!(Severity::Error.to_string(), "error");
    }

    #[test]
    fn test_rule_names_are_unique_kebab_case_and_serialize_as_displayed() {
        let names: BTreeSet<&str> = Rule::ALL.iter().map(|r| r.as_str()).collect();
        assert_eq!(names.len(), Rule::ALL.len());
        for rule in Rule::ALL {
            assert!(rule.as_str().chars().all(|c| c.is_ascii_lowercase() || c == '-'), "{rule}");
            assert_eq!(serde_json::to_value(rule).expect("json"), serde_json::Value::from(rule.to_string()));
        }
    }

    #[test]
    fn test_rule_display_and_from_str_round_trip() {
        for rule in Rule::ALL {
            assert_eq!(rule.to_string().parse::<Rule>(), Ok(rule));
        }
        assert_eq!("nope".parse::<Rule>(), Err(Error::UnknownRule("nope".to_owned())));
    }

    #[test]
    fn test_check_references_name_a_listed_codebase() {
        let codebase = |name: &str| Codebase {
            name: name.to_owned(),
            repo: format!("https://h/{name}"),
            default_branch: None,
            folder: None,
            description: String::new(),
        };
        let listing = |names: &[&str]| {
            manifest().with_codebases(names.iter().map(|name| codebase(name)).collect()).expect("codebases")
        };
        let model = |named: Option<&str>| {
            let mut model = clean_model();
            let code_ref =
                CodeRef { codebase: named.map(str::to_owned), path: "a.rs".to_owned(), symbol: String::new() };
            model.nodes.get_mut(&id("a")).expect("a").code_refs.push(code_ref);
            set_prop(&mut model, "inv", PROP_SOURCE_CODEBASE, named);
            model
        };
        let (unknown, missing) = (Some(Rule::UnknownCodebase), Some(Rule::MissingCodebase));
        for (listed, named, expected) in [
            (&[][..], None, None),
            (&[], Some("web"), unknown),
            (&["web"], None, None),
            (&["web"], Some("web"), None),
            (&["web"], Some("api"), unknown),
            (&["web", "api"], Some("api"), None),
            (&["web", "api"], None, missing),
        ] {
            let found: Vec<_> =
                check(&listing(listed), &model(named)).into_iter().map(|f| (f.rule, f.subject)).collect();
            let both = |rule| ["a", "inv"].map(|node| (rule, Some(node_ref(node)))).to_vec();
            assert_eq!(found, expected.map_or_else(Vec::new, both), "{listed:?} {named:?}");
        }

        let rule = |codebase: Option<&str>| {
            let spec = RuleSpec::ForbidImports { paths: vec!["**".to_owned()], specifiers: vec!["x".to_owned()] };
            let name = RuleName::new("no-x").expect("name");
            let engine = EngineId::new("imports").expect("engine");
            let rule = RuleDef::new(name.clone(), engine, RuleSeverity::Must, "no x".to_owned(), spec).expect("rule");
            BTreeMap::from([(name, rule.with_codebase(codebase.map(str::to_owned)).expect("codebase"))])
        };
        for (named, count) in [(None, 0), (Some("web"), 0), (Some("ghost"), 1)] {
            assert_eq!(check_rule_codebases(&listing(&["web", "api"]), &rule(named)).len(), count, "{named:?}");
        }
    }
}
