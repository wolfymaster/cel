//! The store indicator of the page header: which store holds the model, where, and how it stands
//! against its remote and against the code.

use std::path::Path;

use cel_app::{Freshness, StoreStanding, SyncState, display_location};

use crate::base::Base;
use crate::conflicts_page::CONFLICTS_ROUTE;
use crate::render::esc;

/// What the header says about the model store. Every text in it is untrusted (a backend id and a
/// location come from configuration files a checkout can carry, a problem from a remote), so
/// `html` escapes each field, and the location is shortened for people first.
#[derive(Clone, Debug, PartialEq)]
pub struct StoreBadge {
    backend: String,
    location: String,
    standing: StoreStanding,
}

impl StoreBadge {
    /// `location` is shown without URL userinfo and, when it is a path under `home`, as its last
    /// two segments, never as a full home path.
    pub fn new(backend: &str, location: &str, standing: StoreStanding, home: Option<&Path>) -> Self {
        Self { backend: backend.to_owned(), location: display_location(location, home), standing }
    }

    pub(crate) fn location(&self) -> &str {
        &self.location
    }

    pub(crate) fn standing(&self) -> &StoreStanding {
        &self.standing
    }

    /// The element patched into the header, always with `id="store"`.
    pub fn html(&self, base: &Base) -> String {
        let mut text = esc(&self.backend);
        if !self.location.is_empty() {
            text.push(' ');
            text.push_str(&esc(&self.location));
        }
        if let Some(sync) = self.standing.sync {
            text.push_str(&format!(" &middot; {}", sync_label(sync)));
        }
        if self.standing.freshness.as_ref().is_some_and(is_stale) {
            text.push_str(" &middot; stale vs code");
        }
        let title = match &self.standing.problem {
            Some(problem) => {
                let problem = esc(problem);
                let label = if self.standing.conflicts { "conflicts" } else { "error" };
                text.push_str(&format!(" &middot; <b>{label}</b> <small>{problem}</small>"));
                format!(r#" title="{problem}""#)
            }
            None => String::new(),
        };
        if self.standing.conflicts {
            text.push_str(&format!(r#" &middot; <a href="{}">Settle conflicts</a>"#, base.url(CONFLICTS_ROUTE)));
        }
        format!(r#"<span id="store" class="store"{title}>{text}</span>"#)
    }
}

fn sync_label(state: SyncState) -> &'static str {
    match state {
        SyncState::InSync => "in sync",
        SyncState::Ahead => "ahead",
        SyncState::Behind => "behind",
        SyncState::Diverged => "diverged",
        SyncState::LocalOnly => "local only",
        SyncState::RemoteOnly => "remote only",
        SyncState::NotStored => "no model yet",
    }
}

/// Whether the model has fallen behind the code. A shallow clone cannot tell, so it says nothing.
fn is_stale(freshness: &Freshness) -> bool {
    !matches!(freshness, Freshness::Current | Freshness::Shallow)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn standing(sync: Option<SyncState>, freshness: Option<Freshness>, problem: Option<&str>) -> StoreStanding {
        StoreStanding { sync, freshness, problem: problem.map(str::to_owned), conflicts: false }
    }

    #[test]
    fn test_badge_sync_states_each_have_their_label() {
        let table = [
            (SyncState::InSync, "in sync"),
            (SyncState::Ahead, "ahead"),
            (SyncState::Behind, "behind"),
            (SyncState::Diverged, "diverged"),
            (SyncState::LocalOnly, "local only"),
            (SyncState::RemoteOnly, "remote only"),
            (SyncState::NotStored, "no model yet"),
        ];
        for (state, label) in table {
            let html = StoreBadge::new("sidecar", "", standing(Some(state), None, None), None).html(&Base::root());
            assert!(html.contains(&format!("&middot; {label}<")), "{label}: {html}");
            assert!(html.starts_with(r#"<span id="store""#), "{html}");
        }
    }

    #[test]
    fn test_badge_staleness_and_errors_are_shown() {
        let table = [
            ("current", standing(None, Some(Freshness::Current), None), false),
            ("shallow", standing(None, Some(Freshness::Shallow), None), false),
            ("behind", standing(None, Some(Freshness::Behind { commits: 3 }), None), true),
            ("missing", standing(None, Some(Freshness::CommitMissing), None), true),
        ];
        for (name, standing, stale) in table {
            let html = StoreBadge::new("local-dir", "", standing, None).html(&Base::root());
            assert_eq!(html.contains("stale vs code"), stale, "{name}: {html}");
        }
        let failed =
            StoreBadge::new("sidecar", "", standing(Some(SyncState::Behind), None, Some("pull failed: x")), None);
        let html = failed.html(&Base::root());
        assert!(html.contains("<b>error</b>") && html.contains(r#"title="pull failed: x""#), "{html}");
        assert!(html.contains("<small>pull failed: x</small>"), "the text shows without hovering: {html}");
    }

    #[test]
    fn test_badge_links_to_the_conflicts_page_only_while_there_are_some() {
        let base = Base::project("api");
        let quiet = standing(Some(SyncState::Ahead), None, None);
        let badge = |standing| StoreBadge::new("sidecar", "", standing, None).html(&base);
        assert!(!badge(quiet.clone()).contains("<a "));
        let open = badge(StoreStanding { conflicts: true, ..quiet });
        assert!(open.contains(r#"<a href="/p/api/conflicts">Settle conflicts</a>"#), "{open}");
        let held = badge(StoreStanding { conflicts: true, ..standing(None, None, Some("not sent")) });
        assert!(held.contains("<b>conflicts</b> <small>not sent") && !held.contains("error"), "{held}");
    }

    #[test]
    fn test_badge_without_a_remote_shows_only_the_store() {
        let html = StoreBadge::new("in-repo", ".cel", standing(None, None, None), None).html(&Base::root());
        assert_eq!(html, r#"<span id="store" class="store">in-repo .cel</span>"#);
    }

    #[test]
    fn test_badge_escapes_every_field() {
        let hostile = r#"<script>alert("x")</script>'&"#;
        let badge = StoreBadge::new(hostile, hostile, standing(None, None, Some(hostile)), None);
        let html = badge.html(&Base::root());
        assert!(!html.contains("<script"), "{html}");
        assert!(!html.contains("alert(\"x\")"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
        assert_eq!(html.matches("<span").count(), 1, "{html}");
        assert_eq!(html.matches("<small>").count(), 1, "{html}");
    }

    #[test]
    fn test_badge_shortens_home_paths_and_hides_userinfo() {
        let home = PathBuf::from("/home/wolfy");
        let table = [
            ("under home", "/home/wolfy/code/team/models", "team/models", vec!["/home/wolfy", "code/team"]),
            ("outside home", "/srv/models", "/srv/models", vec!["/home/wolfy"]),
            ("file url under home", "file:///home/wolfy/code/team/models", "team/models", vec!["/home/wolfy", "file:"]),
            ("another user's home", "/home/other/code/team/models", "team/models", vec!["other", "code/"]),
            ("macos home", "/Users/other/work/models", "work/models", vec!["Users", "other"]),
            ("root's home", "/root/work/models", "work/models", vec!["/root"]),
            (
                "url with userinfo",
                "https://user:pw@host.example/team/models.git",
                "https://host.example/team/models.git",
                vec!["pw", "user"],
            ),
            (
                "object-store with its query",
                "s3://models/team?endpoint=https://host.example&region=auto",
                "s3://models/team",
                vec!["endpoint", "region", "host.example"],
            ),
        ];
        for (name, location, shown, hidden) in table {
            let html =
                StoreBadge::new("sidecar", location, standing(None, None, None), Some(&home)).html(&Base::root());
            assert!(html.contains(shown), "{name}: {html}");
            for text in hidden {
                assert!(!html.contains(text), "{name}: {text} in {html}");
            }
        }
    }
}
