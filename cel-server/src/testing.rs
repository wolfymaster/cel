//! Fixtures for the unit tests of this crate.

use std::sync::Arc;

use axum::response::IntoResponse;
use axum::response::sse::{Event, Sse};
use cel_app::{App, AppConfig, InMemoryLayerStore, LiveApp, NeverMerged, OsEntropy, SystemClock};
use cel_core::{Id, Kind, Model, Node};

pub fn id(raw: &str) -> Id {
    Id::new(raw).expect("valid id")
}

pub fn node(raw: &str) -> Node {
    Node {
        id: id(raw),
        kind: Kind::new("service").expect("kind"),
        name: raw.to_owned(),
        parent_id: None,
        tags: Vec::new(),
        contract: String::new(),
        code_refs: Vec::new(),
        notes: String::new(),
        props: std::collections::BTreeMap::new(),
    }
}

/// A real app whose base holds one node, `a`.
pub fn app(config: AppConfig) -> Arc<LiveApp> {
    let app = App::new(
        Arc::new(InMemoryLayerStore::new()),
        Arc::new(NeverMerged),
        SystemClock::new().expect("clock"),
        OsEntropy::new().expect("entropy"),
        config,
    )
    .expect("app");
    let mut base = Model::new();
    base.nodes.insert(id("a"), node("a"));
    app.set_base(base).expect("base");
    Arc::new(app)
}

/// The wire text of `events`, as a client would read it.
pub async fn wire_text(events: Vec<Event>) -> String {
    let stream = tokio_stream::iter(events.into_iter().map(Ok::<_, std::convert::Infallible>));
    let body = Sse::new(stream).into_response().into_body();
    String::from_utf8(axum::body::to_bytes(body, usize::MAX).await.expect("body").to_vec()).expect("utf8")
}

/// Every `$signal[` in `html`. Datastar's signal proxy creates whatever key is read, so a
/// subscript on a list signal that is too short writes a blank entry into it; page code reads
/// lists with methods (`.at`, `.includes`) instead.
pub fn signal_subscripts(html: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (start, _) in html.match_indices('$') {
        let name: String = html[start + 1..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        if !name.is_empty() && html[start + 1 + name.len()..].starts_with('[') {
            found.push(format!("${name}["));
        }
    }
    found
}
