use std::collections::BTreeMap;

use serde::Serialize;

use crate::error::Error;
use crate::manifest::Manifest;
use crate::rules::{RuleDef, RuleName};
use crate::schema::{Edge, Id, Model, Node};
use crate::statechart::Statechart;

const ROOT: &str = ".canvas";
const NODES_DIR: &str = "nodes";
const EDGES_DIR: &str = "edges";
const MACHINES_DIR: &str = "machines";
const RULES_DIR: &str = "rules";
const EXTENSION: &str = ".json";

/// Repo-relative path of the project manifest.
pub const MANIFEST_PATH: &str = ".canvas/canvas.json";
/// Repo-relative path of the curation guide, kept as plain Markdown.
pub const GUIDE_PATH: &str = ".canvas/guide.md";
/// Directory of rule files, one `<name>.json` per rule.
pub const RULES_PATH: &str = ".canvas/rules";

/// Everything a `.canvas/` directory holds. `manifest` is absent in a legacy v0 directory, and
/// `rules` is empty in any directory without a `rules/` folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Canvas {
    pub manifest: Option<Manifest>,
    pub guide: Option<String>,
    pub model: Model,
    pub rules: BTreeMap<RuleName, RuleDef>,
}

/// A loaded canvas and what the loader noticed along the way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Loaded {
    pub canvas: Canvas,
    pub warnings: Vec<Warning>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Warning {
    /// No manifest: the directory predates format v1.
    LegacyV0,
}

/// Sorted keys, 2-space indent, trailing newline: stable, line-diffable text. Key order comes
/// from `serde_json::Value` being a sorted map, so the `preserve_order` feature must stay off.
pub fn canonical<T: Serialize>(value: &T) -> Result<String, Error> {
    let tree = serde_json::to_value(value).map_err(|e| Error::Encode(e.to_string()))?;
    let mut text = serde_json::to_string_pretty(&tree).map_err(|e| Error::Encode(e.to_string()))?;
    text.push('\n');
    Ok(text)
}

/// One file per element, keyed by repo-relative path. Moving a node never rewrites a sibling. A
/// machine's file is named after its owning node.
pub fn serialize(model: &Model) -> Result<BTreeMap<String, String>, Error> {
    let mut files = BTreeMap::new();
    for node in model.nodes.values() {
        files.insert(format!("{ROOT}/{NODES_DIR}/{}{EXTENSION}", node.id), canonical(node)?);
    }
    for edge in model.edges.values() {
        files.insert(format!("{ROOT}/{EDGES_DIR}/{}{EXTENSION}", edge.id), canonical(edge)?);
    }
    for (node, chart) in &model.machines {
        files.insert(format!("{ROOT}/{MACHINES_DIR}/{node}{EXTENSION}"), canonical(chart)?);
    }
    Ok(files)
}

/// Like `serialize`, plus the manifest and the rule files (canonical JSON) and the guide
/// (verbatim) when present.
pub fn serialize_canvas(canvas: &Canvas) -> Result<BTreeMap<String, String>, Error> {
    let mut files = serialize(&canvas.model)?;
    if let Some(manifest) = &canvas.manifest {
        files.insert(MANIFEST_PATH.to_owned(), canonical(manifest)?);
    }
    if let Some(guide) = &canvas.guide {
        files.insert(GUIDE_PATH.to_owned(), guide.clone());
    }
    for (name, rule) in &canvas.rules {
        files.insert(format!("{RULES_PATH}/{name}{EXTENSION}"), canonical(rule)?);
    }
    Ok(files)
}

enum Slot {
    Node(Id),
    Edge(Id),
    Machine(Id),
    Rule(RuleName),
}

fn parse_path(path: &str) -> Result<Slot, Error> {
    let unexpected = || Error::UnexpectedPath(path.to_owned());
    let rest = path.strip_prefix(ROOT).and_then(|r| r.strip_prefix('/')).ok_or_else(unexpected)?;
    let (dir, file) = rest.split_once('/').ok_or_else(unexpected)?;
    let stem = file.strip_suffix(EXTENSION).ok_or_else(unexpected)?;
    match dir {
        NODES_DIR => Ok(Slot::Node(Id::new(stem).map_err(|_| unexpected())?)),
        EDGES_DIR => Ok(Slot::Edge(Id::new(stem).map_err(|_| unexpected())?)),
        MACHINES_DIR => Ok(Slot::Machine(Id::new(stem).map_err(|_| unexpected())?)),
        RULES_DIR => Ok(Slot::Rule(RuleName::new(stem).map_err(|_| unexpected())?)),
        _ => Err(unexpected()),
    }
}

/// Reads only the model, so callers that predate format v1 keep working on v1 repositories. The
/// manifest and guide are still checked: an invalid manifest fails the load.
pub fn deserialize(files: &BTreeMap<String, String>) -> Result<Model, Error> {
    deserialize_canvas(files).map(|loaded| loaded.canvas.model)
}

/// Reads a whole canvas back and rejects anything inconsistent, so a hand-edited or half-merged
/// `.canvas/` never becomes a live model. A directory without a manifest loads with
/// `Warning::LegacyV0`; any path outside the layout is `UnexpectedPath`.
pub fn deserialize_canvas(files: &BTreeMap<String, String>) -> Result<Loaded, Error> {
    let mut model = Model::new();
    let mut manifest = None;
    let mut guide = None;
    let mut rules = BTreeMap::new();
    for (path, text) in files {
        match path.as_str() {
            MANIFEST_PATH => manifest = Some(Manifest::from_json(text)?),
            GUIDE_PATH => guide = Some(text.clone()),
            _ => read_element(&mut model, &mut rules, path, text)?,
        }
    }
    let issues = model.validate();
    if !issues.is_empty() {
        return Err(Error::InvalidModel(issues));
    }
    let warnings = if manifest.is_none() { vec![Warning::LegacyV0] } else { Vec::new() };
    Ok(Loaded { canvas: Canvas { manifest, guide, model, rules }, warnings })
}

fn read_element(
    model: &mut Model,
    rules: &mut BTreeMap<RuleName, RuleDef>,
    path: &str,
    text: &str,
) -> Result<(), Error> {
    let bad_json = |e: serde_json::Error| Error::BadJson { path: path.to_owned(), reason: e.to_string() };
    match parse_path(path)? {
        Slot::Node(path_id) => {
            let node: Node = serde_json::from_str(text).map_err(bad_json)?;
            require_matching_id(path, &path_id, &node.id)?;
            model.nodes.insert(node.id.clone(), node);
        }
        Slot::Edge(path_id) => {
            let edge: Edge = serde_json::from_str(text).map_err(bad_json)?;
            require_matching_id(path, &path_id, &edge.id)?;
            model.edges.insert(edge.id.clone(), edge);
        }
        Slot::Machine(path_id) => {
            let chart: Statechart = serde_json::from_str(text).map_err(bad_json)?;
            model.machines.insert(path_id, chart);
        }
        Slot::Rule(stem) => {
            let rule = RuleDef::from_json(path, text)?;
            if *rule.name() != stem {
                return Err(Error::RuleNameMismatch { path: path.to_owned(), name: rule.name().clone() });
            }
            rules.insert(stem, rule);
        }
    }
    Ok(())
}

fn require_matching_id(path: &str, from_path: &Id, inside: &Id) -> Result<(), Error> {
    if from_path == inside { Ok(()) } else { Err(Error::IdMismatch { path: path.to_owned(), id: inside.clone() }) }
}
