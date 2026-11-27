use canvas_core::{Change, ChangeKind, Diff, Element, Id, Model, Ref, State, StateKind, Statechart, spec_skeleton};

use crate::error::Error;

fn section(out: &mut Vec<String>, heading: &str, lines: Vec<String>) {
    out.push(format!("## {heading}"));
    out.push(String::new());
    if lines.is_empty() {
        out.push("_none_".to_owned());
    } else {
        out.extend(lines);
    }
    out.push(String::new());
}

fn verb(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Added => "added",
        ChangeKind::Modified => "modified",
        ChangeKind::Removed => "removed",
    }
}

/// A Markdown code span that survives backticks in `text`: the fence is one backtick longer than
/// the longest run inside, padded with spaces when the text starts or ends with a backtick, and
/// line breaks and other control characters become spaces so the text stays on one list line.
/// Duplicates the private helper of the same job in `canvas_core`'s statechart module.
fn code(text: &str) -> String {
    let flat: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    if flat.trim().is_empty() {
        return "(empty)".to_owned();
    }
    let (mut longest, mut run) = (0, 0);
    for c in flat.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat(longest + 1);
    let pad = if flat.starts_with('`') || flat.ends_with('`') { " " } else { "" };
    format!("{fence}{pad}{flat}{pad}{fence}")
}

fn node_line(base: &Model, id: &Id, change: &Change) -> String {
    let node = match &change.after {
        Some(Element::Node(node)) => Some(node),
        _ => base.nodes.get(id),
    };
    let detail = node.map_or_else(String::new, |n| format!(" ({}): {}", code(n.kind.as_str()), code(&n.name)));
    format!("- [ ] {} node `{id}`{detail}", verb(change.kind))
}

fn edge_line(base: &Model, id: &Id, change: &Change) -> String {
    let edge = match &change.after {
        Some(Element::Edge(edge)) => Some(edge),
        _ => base.edges.get(id),
    };
    let detail = edge.map_or_else(String::new, |e| {
        let label = if e.label.is_empty() { String::new() } else { format!(" {}", code(&e.label)) };
        format!(": `{}` -> `{}` ({}){label}", e.from, e.to, code(e.kind.as_str()))
    });
    format!("- [ ] {} edge `{id}`{detail}", verb(change.kind))
}

/// The chart a machine had before the layer, for diffing. An added machine diffs against an
/// empty chart with the same root, so its states and transitions all read as additions.
fn chart_before(base: &Model, node: &Id, after: &Statechart) -> Statechart {
    base.machines.get(node).cloned().unwrap_or_else(|| Statechart {
        root: State {
            id: after.root.id.clone(),
            name: after.root.name.clone(),
            kind: StateKind::Atomic,
            initial: None,
            entry: Vec::new(),
            exit: Vec::new(),
            transitions: Vec::new(),
            states: Vec::new(),
        },
    })
}

/// Markdown implementation spec for `changes` against `base`: the structural changes by node, edge
/// and machine, then the core's skeleton for every added or modified machine with its headings
/// demoted two levels under the machine's own section. Deterministic: ordered by ref.
pub(crate) fn build_spec(layer: &str, base: &Model, changes: &Diff) -> Result<String, Error> {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut machines = Vec::new();
    let mut skeletons = Vec::new();
    for (reference, change) in changes {
        match reference {
            Ref::Node(id) => nodes.push(node_line(base, id, change)),
            Ref::Edge(id) => edges.push(edge_line(base, id, change)),
            Ref::Machine(id) => {
                machines.push(format!("- [ ] {} machine on node `{id}`", verb(change.kind)));
                if let Some(Element::Machine(after)) = &change.after {
                    let skeleton = spec_skeleton(id.as_str(), &chart_before(base, id, after), after)?;
                    skeletons.push(
                        skeleton
                            .lines()
                            .map(|l| if l.starts_with('#') { format!("##{l}") } else { l.to_owned() })
                            .collect::<Vec<_>>()
                            .join("\n"),
                    );
                }
            }
        }
    }

    let mut out = vec![format!("# Layer spec: {layer}"), String::new()];
    section(&mut out, "Nodes", nodes);
    section(&mut out, "Edges", edges);
    section(&mut out, "Machines", machines);
    out.extend(skeletons);
    Ok(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use canvas_core::{Edge, Kind, Node};

    use super::*;

    fn node(name: &str, kind: &str) -> Node {
        Node {
            id: Id::new("n1").expect("id"),
            kind: Kind::new(kind).expect("kind"),
            name: name.to_owned(),
            parent_id: None,
            tags: Vec::new(),
            contract: String::new(),
            code_refs: Vec::new(),
            notes: String::new(),
            props: Default::default(),
        }
    }

    #[test]
    fn test_code_escapes_user_text() {
        let cases = [
            ("plain", "`plain`"),
            ("has `tick`", "`` has `tick` ``"),
            ("`edge`", "`` `edge` ``"),
            ("two``ticks", "```two``ticks```"),
            ("line one\nline two", "`line one line two`"),
            ("crlf\r\nhere", "`crlf  here`"),
            ("# heading", "`# heading`"),
            ("", "(empty)"),
            ("  \n ", "(empty)"),
        ];
        for (text, want) in cases {
            assert_eq!(code(text), want, "{text:?}");
        }
    }

    #[test]
    fn test_build_spec_hostile_names_stay_on_one_line() {
        let hostile = node("evil\n## Injected heading\n- [x] fake `task`", "k`ind");
        let mut changes = Diff::new();
        changes.insert(
            Ref::Node(hostile.id.clone()),
            Change { kind: ChangeKind::Added, after: Some(Element::Node(hostile)) },
        );
        let edge = Edge {
            id: Id::new("e1").expect("id"),
            from: Id::new("a").expect("id"),
            to: Id::new("b").expect("id"),
            kind: Kind::new("calls").expect("kind"),
            label: "# not a heading\nsecond line".to_owned(),
        };
        changes
            .insert(Ref::Edge(edge.id.clone()), Change { kind: ChangeKind::Added, after: Some(Element::Edge(edge)) });

        let spec = build_spec("layer", &Model::new(), &changes).expect("spec");
        assert!(!spec.lines().any(|l| l.starts_with("## Injected") || l.starts_with("- [x]")), "{spec}");
        assert!(
            spec.contains("added node `n1` (``k`ind``): `` evil ## Injected heading - [x] fake `task` ``"),
            "{spec}"
        );
        assert!(spec.contains("`# not a heading second line`"), "{spec}");
    }
}
