use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use canvas_core::{ChangeKind, Element, Model, Ref, diff};

use crate::error::Error;
use crate::store;

/// Changed elements grouped by change and element kind; each entry is a display name.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub added: BTreeMap<String, Vec<String>>,
    pub modified: BTreeMap<String, Vec<String>>,
    pub removed: BTreeMap<String, Vec<String>>,
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (title, group) in [("added", &self.added), ("modified", &self.modified), ("removed", &self.removed)] {
            writeln!(f, "{title}: {}", group.values().map(Vec::len).sum::<usize>())?;
            for (kind, names) in group {
                writeln!(f, "  {kind}: {}", names.len())?;
                for name in names {
                    writeln!(f, "    {name}")?;
                }
            }
        }
        Ok(())
    }
}

pub fn layer(base_dir: &Path, branch_dir: &Path) -> Result<Summary, Error> {
    Ok(summarize(&store::load(base_dir)?, &store::load(branch_dir)?))
}

/// A single layer has no conflicts by construction, so the summary is the whole story.
fn summarize(base: &Model, branch: &Model) -> Summary {
    let mut summary = Summary::default();
    for (reference, change) in diff(base, branch) {
        let element = match &change.after {
            Some(element) => element.clone(),
            None => match removed_element(base, &reference) {
                Some(element) => element,
                None => continue,
            },
        };
        let (kind, name) = describe(&element);
        let group = match change.kind {
            ChangeKind::Added => &mut summary.added,
            ChangeKind::Modified => &mut summary.modified,
            ChangeKind::Removed => &mut summary.removed,
        };
        group.entry(kind).or_default().push(name);
    }
    summary
}

fn removed_element(base: &Model, reference: &Ref) -> Option<Element> {
    match reference {
        Ref::Node(id) => base.nodes.get(id).cloned().map(Element::Node),
        Ref::Edge(id) => base.edges.get(id).cloned().map(Element::Edge),
        Ref::Machine(id) => base.machines.get(id).cloned().map(Element::Machine),
    }
}

fn describe(element: &Element) -> (String, String) {
    match element {
        Element::Node(node) => (format!("node/{}", node.kind.as_str()), format!("{} ({})", node.name, node.id)),
        Element::Edge(edge) => {
            (format!("edge/{}", edge.kind.as_str()), format!("{} -> {}: {}", edge.from, edge.to, edge.label))
        }
        Element::Machine(_) => ("machine".to_owned(), String::new()),
    }
}
