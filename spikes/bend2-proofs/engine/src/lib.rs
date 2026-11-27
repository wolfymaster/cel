//! Edge rules read from a JSON spec (`../rules.json`) and evaluated over a canvas-core `Model`.
//! The same spec is turned into Bend by `../gen_bend.py`; `../differential.py` runs both and
//! fails on any disagreement.
//!
//! A rule flags an edge when some `when` clause matches and no `unless` clause does. A clause
//! matches when every field it sets holds; it must set at least one field.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use canvas_core::{Model, Node};
use serde::{Deserialize, Serialize};

pub const SPEC_FORMAT: u32 = 1;
const KIND_SERVICE: &str = "service";
const AREA_TAG_PREFIX: &str = "area:";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("reading {path}: {source}")]
    Read { path: PathBuf, source: std::io::Error },
    #[error("parsing the rule spec: {0}")]
    SpecJson(#[from] serde_json::Error),
    #[error("rule spec format {0} is not {SPEC_FORMAT}")]
    SpecFormat(u32),
    #[error("rule spec names {what} {value} twice")]
    SpecDuplicate { what: &'static str, value: String },
    #[error("rule {0} has a clause that sets no field, which would match every edge")]
    SpecEmptyClause(String),
    #[error("loading the canvas: {0}")]
    Load(#[from] canvas_core::Error),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Clause {
    pub edge_kind: Option<String>,
    pub src_owner: Option<String>,
    pub dst_owner: Option<String>,
    pub dst_kind: Option<String>,
    pub dst_area: Option<String>,
    pub src_under: Option<String>,
    pub dst_under: Option<String>,
    /// Both endpoints have an owning service and the two differ.
    pub cross_service: Option<bool>,
}

impl Clause {
    fn is_empty(&self) -> bool {
        *self == Clause::default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleSpec {
    pub name: String,
    /// The number the Bend program prints for this rule.
    pub code: u32,
    pub invariant: String,
    pub message: String,
    pub when: Vec<Clause>,
    pub unless: Vec<Clause>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub format: u32,
    pub rules: Vec<RuleSpec>,
}

impl Spec {
    pub fn from_json(text: &str) -> Result<Self, Error> {
        let spec: Spec = serde_json::from_str(text)?;
        if spec.format != SPEC_FORMAT {
            return Err(Error::SpecFormat(spec.format));
        }
        let mut names = BTreeSet::new();
        let mut codes = BTreeSet::new();
        for rule in &spec.rules {
            if !names.insert(rule.name.as_str()) {
                return Err(Error::SpecDuplicate { what: "rule", value: rule.name.clone() });
            }
            if !codes.insert(rule.code) {
                return Err(Error::SpecDuplicate { what: "code", value: rule.code.to_string() });
            }
            if rule.when.iter().chain(&rule.unless).any(Clause::is_empty) {
                return Err(Error::SpecEmptyClause(rule.name.clone()));
            }
        }
        Ok(spec)
    }

    pub fn read(path: &Path) -> Result<Self, Error> {
        let text = std::fs::read_to_string(path).map_err(|source| Error::Read { path: path.to_owned(), source })?;
        Self::from_json(&text)
    }
}

/// One flagged edge, in the shape both engines print.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Violation {
    pub rule: String,
    pub invariant: String,
    pub element: String,
}

/// A deliberate bug, so the differential test can show it catches one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plant {
    None,
    /// `owner` answers the nearest service instead of the topmost.
    NearestOwner,
}

pub fn area_of(node: &Node) -> Option<&str> {
    node.tags.iter().find_map(|t| t.strip_prefix(AREA_TAG_PREFIX))
}

struct Tree<'a> {
    model: &'a Model,
    plant: Plant,
}

impl<'a> Tree<'a> {
    /// `id` and its ancestors, nearest first. Stops at a repeat, so a corrupt model cannot loop it.
    fn chain(&self, id: &'a str) -> Vec<&'a str> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        let mut cur = Some(id);
        while let Some(c) = cur {
            if !seen.insert(c) {
                break;
            }
            out.push(c);
            cur = self
                .model
                .nodes
                .values()
                .find(|n| n.id.as_str() == c)
                .and_then(|n| n.parent_id.as_ref())
                .map(|p| p.as_str());
        }
        out
    }

    fn is_service(&self, id: &str) -> bool {
        self.model.nodes.values().any(|n| n.id.as_str() == id && n.kind.as_str() == KIND_SERVICE)
    }

    /// The topmost service containing `id`, `id` included.
    fn owner(&self, id: &'a str) -> Option<&'a str> {
        let chain = self.chain(id);
        match self.plant {
            Plant::None => chain.into_iter().rfind(|c| self.is_service(c)),
            Plant::NearestOwner => chain.into_iter().find(|c| self.is_service(c)),
        }
    }

    fn under(&self, id: &'a str, ancestor: &str) -> bool {
        self.chain(id).contains(&ancestor)
    }
}

fn holds(tree: &Tree<'_>, clause: &Clause, edge: &canvas_core::Edge) -> bool {
    let (src, dst) = (edge.from.as_str(), edge.to.as_str());
    let target = tree.model.nodes.values().find(|n| n.id.as_str() == dst);
    let is = |want: &Option<String>, got: Option<&str>| want.as_deref().is_none_or(|w| got == Some(w));
    let cross = || match (tree.owner(src), tree.owner(dst)) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    };
    is(&clause.edge_kind, Some(edge.kind.as_str()))
        && is(&clause.src_owner, tree.owner(src))
        && is(&clause.dst_owner, tree.owner(dst))
        && is(&clause.dst_kind, target.map(|t| t.kind.as_str()))
        && is(&clause.dst_area, target.and_then(area_of))
        && clause.src_under.as_deref().is_none_or(|a| tree.under(src, a))
        && clause.dst_under.as_deref().is_none_or(|a| tree.under(dst, a))
        && clause.cross_service.is_none_or(|want| cross() == want)
}

/// Every edge the spec's rules flag, sorted.
pub fn check(spec: &Spec, model: &Model, plant: Plant) -> Vec<Violation> {
    let tree = Tree { model, plant };
    let mut out = Vec::new();
    for rule in &spec.rules {
        for edge in model.edges.values() {
            let flagged =
                rule.when.iter().any(|c| holds(&tree, c, edge)) && !rule.unless.iter().any(|c| holds(&tree, c, edge));
            if flagged {
                out.push(Violation {
                    rule: rule.name.clone(),
                    invariant: rule.invariant.clone(),
                    element: format!("edge:{}", edge.id),
                });
            }
        }
    }
    out.sort();
    out
}

/// Reads `<dir>` (a `.canvas/` directory) through the canvas-core loader.
pub fn load(dir: &Path) -> Result<Model, Error> {
    let mut files = BTreeMap::new();
    for sub in ["", "nodes", "edges", "machines"] {
        let path = dir.join(sub);
        if !path.is_dir() {
            continue;
        }
        let entries = std::fs::read_dir(&path).map_err(|source| Error::Read { path: path.clone(), source })?;
        for entry in entries {
            let entry = entry.map_err(|source| Error::Read { path: path.clone(), source })?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let keep =
                if sub.is_empty() { name == "canvas.json" || name == "guide.md" } else { name.ends_with(".json") };
            if !keep {
                continue;
            }
            let file = entry.path();
            let text = std::fs::read_to_string(&file).map_err(|source| Error::Read { path: file.clone(), source })?;
            let key = if sub.is_empty() { format!(".canvas/{name}") } else { format!(".canvas/{sub}/{name}") };
            files.insert(key, text);
        }
    }
    Ok(canvas_core::deserialize_canvas(&files)?.canvas.model)
}

#[cfg(test)]
mod tests;
