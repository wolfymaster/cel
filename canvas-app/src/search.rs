use canvas_core::{Id, Model, Node};

/// Which part of a node matched the query; the first of these that matches is reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchField {
    Id,
    Name,
    Kind,
    Tag,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub id: Id,
    pub name: String,
    pub kind: String,
    pub parent_id: Option<Id>,
    pub matched: SearchField,
}

fn matched_field(node: &Node, needle: &str) -> Option<SearchField> {
    let contains = |text: &str| text.to_lowercase().contains(needle);
    if contains(node.id.as_str()) {
        Some(SearchField::Id)
    } else if contains(&node.name) {
        Some(SearchField::Name)
    } else if contains(node.kind.as_str()) {
        Some(SearchField::Kind)
    } else if node.tags.iter().any(|t| contains(t)) {
        Some(SearchField::Tag)
    } else {
        None
    }
}

/// Nodes of `model` whose id, name, kind or a tag contains `query`, ignoring case, ordered by id
/// and cut to `limit`.
pub(crate) fn search_nodes(model: &Model, query: &str, limit: usize) -> Vec<SearchHit> {
    let needle = query.to_lowercase();
    model
        .nodes
        .values()
        .filter_map(|node| {
            matched_field(node, &needle).map(|matched| SearchHit {
                id: node.id.clone(),
                name: node.name.clone(),
                kind: node.kind.as_str().to_owned(),
                parent_id: node.parent_id.clone(),
                matched,
            })
        })
        .take(limit)
        .collect()
}
