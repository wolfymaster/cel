use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use canvas_core::Model;

use crate::error::Error;
use crate::store;

/// Outcome of `check`: element counts per kind and every code ref whose path is missing.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub node_kinds: BTreeMap<String, usize>,
    pub edge_kinds: BTreeMap<String, usize>,
    pub unresolved: Vec<String>,
}

impl Report {
    pub fn is_clean(&self) -> bool {
        self.unresolved.is_empty()
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "nodes: {}", self.node_kinds.values().sum::<usize>())?;
        for (kind, count) in &self.node_kinds {
            writeln!(f, "  {kind}: {count}")?;
        }
        writeln!(f, "edges: {}", self.edge_kinds.values().sum::<usize>())?;
        for (kind, count) in &self.edge_kinds {
            writeln!(f, "  {kind}: {count}")?;
        }
        writeln!(f, "unresolved code refs: {}", self.unresolved.len())?;
        for line in &self.unresolved {
            writeln!(f, "  {line}")?;
        }
        Ok(())
    }
}

/// Loads and validates `<dir>/.canvas/` (load rejects an inconsistent model) and checks that every
/// code ref path exists under `dir`.
pub fn check(dir: &Path) -> Result<Report, Error> {
    let model = store::load(dir)?;
    Ok(report(&model, dir))
}

fn report(model: &Model, dir: &Path) -> Report {
    let mut report = Report::default();
    for node in model.nodes.values() {
        *report.node_kinds.entry(node.kind.as_str().to_owned()).or_default() += 1;
        for code_ref in &node.code_refs {
            if !dir.join(&code_ref.path).exists() {
                report.unresolved.push(format!("{}: {}", node.id, code_ref.path));
            }
        }
    }
    for edge in model.edges.values() {
        *report.edge_kinds.entry(edge.kind.as_str().to_owned()).or_default() += 1;
    }
    report
}
