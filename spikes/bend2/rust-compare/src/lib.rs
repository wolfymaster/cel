//! The rules of `rules.bend`, written twice more over the canvas-core `Model`: as plain Rust
//! predicates (`predicates`) and as Datalog (`datalog`, via `crepe`). Both answer the same
//! `Violation` list so the three implementations can be compared on one model.

pub mod datalog;
pub mod predicates;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use canvas_core::{Model, PROP_SEVERITY};
use serde::Serialize;

pub const SVC_DB: &str = "svc-db";
pub const SVC_NATS: &str = "svc-nats";
pub const SVC_BUNDLED_MODULE: &str = "svc-bundled-module";
pub const KIND_SERVICE: &str = "service";
pub const KIND_STORE: &str = "store";
pub const EDGE_CALLS: &str = "calls";
pub const EDGE_DEPENDS: &str = "depends";
pub const EDGE_PUBLISHES: &str = "publishes";
pub const EDGE_WRITES: &str = "writes";
pub const AREA_STORAGE: &str = "storage";
const AREA_TAG_PREFIX: &str = "area:";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("reading {path}: {source}")]
    Read { path: PathBuf, source: std::io::Error },
    #[error("loading the canvas: {0}")]
    Load(#[from] canvas_core::Error),
    #[error("{0} has no canvas.json")]
    NoManifest(PathBuf),
    #[error("invariant {0} has no severity prop")]
    NoSeverity(String),
}

/// One rule of the pack. Names match `rules.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Rule {
    DbOnly,
    ModulesRequest,
    BusCloudevents,
    ServiceHasArea,
    SingleWriter,
    MaxChildren,
    ContainmentAcyclic,
    ServiceDependsAcyclic,
}

impl Rule {
    /// The invariant node the rule checks, when the model has one.
    pub fn invariant(self) -> Option<&'static str> {
        match self {
            Rule::DbOnly => Some("inv-db-only"),
            Rule::ModulesRequest => Some("inv-modules-request"),
            Rule::BusCloudevents => Some("inv-bus-cloudevents"),
            _ => None,
        }
    }

    fn default_severity(self) -> &'static str {
        match self {
            Rule::MaxChildren => "should",
            _ => "must",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Rule::DbOnly => "edge into a database store starts outside svc-db",
            Rule::ModulesRequest => "module code publishes or reaches into the bus",
            Rule::BusCloudevents => "direct call between two services instead of an event on the bus",
            Rule::ServiceHasArea => "service has no area tag",
            Rule::SingleWriter => "store is written by more than one service",
            Rule::MaxChildren => "container has more children than conventions.max_children",
            Rule::ContainmentAcyclic => "node is its own ancestor",
            Rule::ServiceDependsAcyclic => "service depends on itself through other services",
        }
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Rule::DbOnly => "db-only",
            Rule::ModulesRequest => "modules-request",
            Rule::BusCloudevents => "bus-cloudevents",
            Rule::ServiceHasArea => "service-has-area",
            Rule::SingleWriter => "single-writer",
            Rule::MaxChildren => "max-children",
            Rule::ContainmentAcyclic => "containment-acyclic",
            Rule::ServiceDependsAcyclic => "service-depends-acyclic",
        };
        f.write_str(name)
    }
}

/// What a rule flagged, before severity and wording are attached.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Hit {
    Node(Rule, String),
    Edge(Rule, String),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Violation {
    pub invariant_id: String,
    pub rule: String,
    pub severity: String,
    pub element_refs: Vec<String>,
    pub message: String,
}

pub fn area_of(node: &canvas_core::Node) -> Option<&str> {
    node.tags.iter().find_map(|t| t.strip_prefix(AREA_TAG_PREFIX))
}

/// Turns hits into the report shape, taking severity from the invariant node when there is one.
pub fn report(model: &Model, mut hits: Vec<Hit>) -> Result<Vec<Violation>, Error> {
    hits.sort();
    hits.dedup();
    let mut out = Vec::with_capacity(hits.len());
    for hit in hits {
        let (rule, element) = match hit {
            Hit::Node(rule, id) => (rule, format!("node:{id}")),
            Hit::Edge(rule, id) => (rule, format!("edge:{id}")),
        };
        let (invariant_id, severity) = match rule.invariant() {
            Some(inv) => {
                let severity = model
                    .nodes
                    .values()
                    .find(|n| n.id.as_str() == inv)
                    .and_then(|n| n.props.get(PROP_SEVERITY))
                    .ok_or_else(|| Error::NoSeverity(inv.to_owned()))?;
                (inv.to_owned(), severity.clone())
            }
            None => (format!("rule:{rule}"), rule.default_severity().to_owned()),
        };
        out.push(Violation {
            invariant_id,
            rule: rule.to_string(),
            severity,
            element_refs: vec![element],
            message: rule.message().to_owned(),
        });
    }
    out.sort();
    Ok(out)
}

/// Reads `<dir>` (a `.canvas/` directory) through the canvas-core loader.
pub fn load(dir: &Path) -> Result<(Model, u32), Error> {
    let mut files = BTreeMap::new();
    for sub in ["", "nodes", "edges", "machines"] {
        let path = dir.join(sub);
        if !path.is_dir() {
            continue;
        }
        let entries = std::fs::read_dir(&path).map_err(|source| Error::Read { path: path.clone(), source })?;
        for entry in entries {
            let entry = entry.map_err(|source| Error::Read { path: path.clone(), source })?;
            let file = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let keep =
                if sub.is_empty() { name == "canvas.json" || name == "guide.md" } else { name.ends_with(".json") };
            if !keep {
                continue;
            }
            let text = std::fs::read_to_string(&file).map_err(|source| Error::Read { path: file.clone(), source })?;
            let key = if sub.is_empty() { format!(".canvas/{name}") } else { format!(".canvas/{sub}/{name}") };
            files.insert(key, text);
        }
    }
    let loaded = canvas_core::deserialize_canvas(&files)?;
    let manifest = loaded.canvas.manifest.ok_or_else(|| Error::NoManifest(dir.to_owned()))?;
    Ok((loaded.canvas.model, manifest.conventions().max_children))
}

#[cfg(test)]
mod tests {
    use super::*;
    use canvas_core::{Edge, Node};
    use serde_json::json;

    fn node(id: &str, kind: &str, parent: Option<&str>, area: Option<&str>) -> Node {
        let tags: Vec<String> = area.map(|a| format!("area:{a}")).into_iter().collect();
        serde_json::from_value(json!({
            "id": id, "kind": kind, "name": id, "parent_id": parent, "tags": tags,
            "contract": "", "code_refs": []
        }))
        .unwrap()
    }

    fn edge(id: &str, kind: &str, from: &str, to: &str) -> Edge {
        serde_json::from_value(json!({"id": id, "kind": kind, "from": from, "to": to, "label": ""})).unwrap()
    }

    /// svc-db owns the store; svc-api calls only svc-db; svc-api depends on svc-nats.
    fn clean_model() -> Model {
        let mut m = Model::new();
        let nodes = [
            node(SVC_DB, "service", None, Some("storage")),
            node("db-repo", "module", Some(SVC_DB), Some("storage")),
            node("db-store", "store", Some(SVC_DB), Some("storage")),
            node("svc-api", "service", None, Some("ui")),
            node("api-routes", "module", Some("svc-api"), Some("ui")),
            node(SVC_NATS, "service", None, Some("events")),
            node(SVC_BUNDLED_MODULE, "module", None, Some("modules")),
            node("mdl-fn", "module", Some(SVC_BUNDLED_MODULE), Some("modules")),
        ];
        for n in nodes {
            m.nodes.insert(n.id.clone(), n);
        }
        let edges = [
            edge("e-repo-store", "writes", "db-repo", "db-store"),
            edge("e-api-db", "calls", "api-routes", "db-repo"),
            edge("e-api-nats", "depends", "svc-api", SVC_NATS),
        ];
        for e in edges {
            m.edges.insert(e.id.clone(), e);
        }
        m
    }

    fn broken_model() -> Model {
        let mut m = clean_model();
        let extra = [
            edge("x-db", "writes", "api-routes", "db-store"),
            edge("x-mod", "publishes", "mdl-fn", SVC_NATS),
            edge("x-cycle", "depends", SVC_NATS, "svc-api"),
            edge("x-bus", "calls", "api-routes", SVC_NATS),
        ];
        for e in extra {
            m.edges.insert(e.id.clone(), e);
        }
        m
    }

    fn sorted(mut hits: Vec<Hit>) -> Vec<Hit> {
        hits.sort();
        hits.dedup();
        hits
    }

    #[test]
    fn test_predicates_clean_model_has_no_hits() {
        assert_eq!(predicates::check(&clean_model(), 8), vec![]);
    }

    #[test]
    fn test_datalog_clean_model_has_no_hits() {
        assert_eq!(datalog::check(&clean_model(), 8), vec![]);
    }

    #[test]
    fn test_predicates_broken_model_flags_each_rule() {
        let hits = sorted(predicates::check(&broken_model(), 8));
        let e = |r, id: &str| Hit::Edge(r, id.to_owned());
        let n = |r, id: &str| Hit::Node(r, id.to_owned());
        assert_eq!(
            hits,
            sorted(vec![
                e(Rule::DbOnly, "x-db"),
                e(Rule::ModulesRequest, "x-mod"),
                e(Rule::BusCloudevents, "x-bus"),
                e(Rule::SingleWriter, "x-db"),
                e(Rule::SingleWriter, "e-repo-store"),
                n(Rule::ServiceDependsAcyclic, "svc-api"),
                n(Rule::ServiceDependsAcyclic, SVC_NATS),
            ])
        );
    }

    #[test]
    fn test_datalog_matches_predicates_on_broken_model() {
        let m = broken_model();
        assert_eq!(sorted(datalog::check(&m, 8)), sorted(predicates::check(&m, 8)));
    }

    #[test]
    fn test_predicates_max_children_flags_container() {
        let m = clean_model();
        let hits = predicates::check(&m, 1);
        assert!(hits.contains(&Hit::Node(Rule::MaxChildren, SVC_DB.to_owned())));
        assert_eq!(sorted(datalog::check(&m, 1)), sorted(hits));
    }

    #[test]
    fn test_report_missing_invariant_is_error() {
        let m = broken_model();
        let err = report(&m, vec![Hit::Edge(Rule::DbOnly, "x-db".to_owned())]);
        assert!(matches!(err, Err(Error::NoSeverity(id)) if id == "inv-db-only"));
    }
}
