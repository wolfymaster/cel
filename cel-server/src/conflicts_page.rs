//! The Conflicts page: what this store and its remote changed differently, both versions side by
//! side, with a button to keep one of them.
//!
//! Branch names, targets and model text can come from a remote and so are untrusted: every piece
//! goes through `esc`, and through `percent_encode` in an address.

use std::collections::BTreeSet;

use cel_app::{BranchConflicts, ConflictChange, OpenConflict};

use crate::base::Base;
use crate::plan_page::{Section, clip, percent_encode, shell};
use crate::render::esc;

pub(crate) const CONFLICTS_ROUTE: &str = "/conflicts";
pub(crate) const SETTLE_ROUTE: &str = "/conflicts/settle";

/// A page of more helps nobody: settling these brings up the next.
pub(crate) const MAX_SHOWN_CONFLICTS: usize = 100;
/// Longest text shown of one side; an element is far shorter, a guide may not be.
const MAX_SIDE_CHARS: usize = 20_000;

/// `open` is `None` when the project's store has no remote.
pub(crate) fn page(base: &Base, open: Option<&[BranchConflicts]>) -> String {
    shell(base, "cel conflicts", "", &fragment(base, open, None), "", Section::Other)
}

/// The part of the page a choice replaces. `notice` says why the last one was not made.
pub(crate) fn fragment(base: &Base, open: Option<&[BranchConflicts]>, notice: Option<&str>) -> String {
    let notice =
        notice.map_or_else(String::new, |text| format!(r#"<p role="alert"><strong>{}</strong></p>"#, esc(text)));
    let body = match open {
        None => r#"<p class="empty">This project's model has no remote, so nothing can conflict.</p>"#.to_owned(),
        Some([]) => r#"<p class="empty">No conflicts. Everything is settled.</p>"#.to_owned(),
        Some(open) => listed(base, open),
    };
    format!(r#"<div id="conflicts"><h1>Conflicts</h1>{notice}{body}</div>"#)
}

fn listed(base: &Base, open: &[BranchConflicts]) -> String {
    let total: usize = open.iter().map(|branch| branch.conflicts.len()).sum();
    let cards: String = open
        .iter()
        .flat_map(|branch| branch.conflicts.iter().map(move |conflict| (branch, conflict)))
        .take(MAX_SHOWN_CONFLICTS)
        .map(|(branch, conflict)| card(base, branch, conflict))
        .collect();
    let more = match total.saturating_sub(MAX_SHOWN_CONFLICTS) {
        0 => String::new(),
        hidden => format!(r#"<p class="muted">{hidden} more follow once these are settled.</p>"#),
    };
    format!(
        r#"<p class="description">You and a teammate changed the same thing. Your version is in use for now, and the branch is not sent until every conflict on it is settled. Lines only one version has are marked.</p><ul class="release-cards">{cards}</ul>{more}"#
    )
}

fn card(base: &Base, branch: &BranchConflicts, open: &OpenConflict) -> String {
    let (name, target) = (branch.branch.to_string(), open.conflict.target.to_string());
    let seen =
        branch.remote.as_ref().map_or_else(String::new, |seen| format!("&seen={}", percent_encode(&seen.to_string())));
    let button = |keep: &str, label: &str| {
        let url = format!(
            "{}?branch={}&target={}&keep={keep}{seen}",
            base.url(SETTLE_ROUTE),
            percent_encode(&name),
            percent_encode(&target)
        );
        format!(r#"<button type="button" data-on:click="{}">{label}</button>"#, esc(&format!("@post('{url}')")))
    };
    // A remote without the model has no version to take.
    let theirs = if branch.remote.is_some() { button("theirs", "Use the remote's") } else { String::new() };
    format!(
        r#"<li class="release-card"><strong>{target}</strong><div class="muted">on {name}: you {did} it, the remote {they_did} it</div><div class="sides">{left}{right}</div><p>{mine} {theirs}</p></li>"#,
        target = esc(&target),
        name = esc(&name),
        did = open.conflict.ours,
        they_did = open.conflict.theirs,
        left = side("Yours", open.ours.as_deref(), open.theirs.as_deref()),
        right = side("The remote's", open.theirs.as_deref(), open.ours.as_deref()),
        mine = button("ours", "Keep yours"),
    )
}

/// One version, with the lines the `other` lacks marked.
fn side(label: &str, text: Option<&str>, other: Option<&str>) -> String {
    let Some(text) = text else {
        return format!(r#"<div><h3>{label}</h3><p class="empty">Not there ({}).</p></div>"#, ConflictChange::Removed);
    };
    let known: BTreeSet<&str> = other.into_iter().flat_map(str::lines).collect();
    let shown = clip(text, MAX_SIDE_CHARS);
    let lines: Vec<String> = shown
        .lines()
        .map(|line| if known.contains(line) { esc(line) } else { format!("<mark>{}</mark>", esc(line)) })
        .collect();
    format!("<div><h3>{label}</h3><pre>{}</pre></div>", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use cel_app::{BranchName, ConflictTarget, ElementConflict};

    use super::*;

    fn open(remote: Option<&str>, count: usize) -> BranchConflicts {
        let conflict = |i: usize| OpenConflict {
            conflict: ElementConflict {
                target: ConflictTarget::File(format!(".cel/rules/<i>'{i}.json")),
                ours: ConflictChange::Modified,
                theirs: ConflictChange::Removed,
            },
            ours: Some("<script>\nsame".to_owned()),
            theirs: remote.map(|_| "same".to_owned()),
        };
        BranchConflicts {
            branch: BranchName::new("feat/x").expect("branch"),
            remote: remote.map(|id| id.parse().expect("content id")),
            conflicts: (0..count).map(conflict).collect(),
        }
    }

    #[test]
    fn test_fragment_escapes_everything_and_posts_under_the_project_base() {
        let html = fragment(&Base::project("api"), Some(&[open(Some("abc"), 1)]), Some("<b>no</b>"));
        assert!(!html.contains("<script>") && !html.contains("<i>") && !html.contains("<b>no"), "{html}");
        assert!(html.contains("<mark>&lt;script&gt;</mark>\nsame"), "only the line that differs is marked: {html}");
        let address = "/p/api/conflicts/settle?branch=feat%2Fx&amp;target=file%3A.cel%2Frules%2F%3Ci%3E%270.json";
        assert!(html.contains(&format!("@post(&#39;{address}&amp;keep=theirs&amp;seen=abc&#39;)")), "{html}");
    }

    #[test]
    fn test_fragment_offers_only_what_can_be_done() {
        let gone = fragment(&Base::root(), Some(&[open(None, 1)]), None);
        assert!(gone.contains("Keep yours") && !gone.contains("keep=theirs"), "{gone}");
        assert!(gone.contains("Not there"), "{gone}");
        let many = fragment(&Base::root(), Some(&[open(None, MAX_SHOWN_CONFLICTS + 2)]), None);
        assert_eq!(many.matches("Keep yours").count(), MAX_SHOWN_CONFLICTS);
        assert!(many.contains("2 more follow"), "{many}");
        assert!(fragment(&Base::root(), Some(&[]), None).contains("Everything is settled"));
        assert!(fragment(&Base::root(), None, None).contains("no remote"));
    }
}
