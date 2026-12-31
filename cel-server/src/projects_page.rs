//! The Projects page: every project of the server, and every question waiting on the person in
//! any of them.
//!
//! Project and plan names are untrusted text, so they go through `esc` before they reach markup,
//! and URLs are built from validated project names and percent-encoded plan names.

use std::path::PathBuf;

use cel_app::{AppChange, CodebaseState, Freshness, PlanSummary, ReleaseView, is_access_failure};
use cel_core::ReleaseStatus;

use crate::base::Base;
use crate::chat_panel::plain;
use crate::plan_page::{
    NOTIFY_SCRIPT, PLANS_ROUTE, PROJECTS_ROUTE, RELEASES_ROUTE, STREAM_RETRY_MAX_COUNT, Section, plan_href,
    progress_bar, shell,
};
use crate::render::esc;
use crate::server::CodebaseStates;
use crate::ssh_keys_page::{Holds, Pull, SSH_KEYS_ROUTE, SshRepository};

pub(crate) const PROJECTS_ROOT_ID: &str = "projects-root";

/// Whether a change in a project is something the page shows.
pub(crate) fn shows(change: &AppChange) -> bool {
    matches!(change, AppChange::PlanChanged { .. } | AppChange::ReleaseChanged { .. })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum ProjectState {
    #[default]
    Running,
    /// The project could not start; the text says why.
    Failed(String),
}

/// A step of a plan that waits for an answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Waiting {
    pub project: String,
    pub plan_name: String,
    pub plan_title: String,
    pub node_title: String,
    pub question: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReleaseLine {
    pub name: String,
    pub title: String,
    pub status: ReleaseStatus,
    pub done: usize,
    pub total: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProjectCard {
    pub name: String,
    pub path: PathBuf,
    pub state: ProjectState,
    /// Top-level plans.
    pub plans: usize,
    /// Releases that have not shipped.
    pub releases: Vec<ReleaseLine>,
    pub shipped: usize,
    pub waiting: Vec<Waiting>,
    /// Empty for a project that lists none.
    pub codebases: CodebaseStates,
    pub ssh: Vec<SshRepository>,
}

impl ProjectCard {
    pub(crate) fn running(name: String, path: PathBuf, views: &[ReleaseView], plans: &[PlanSummary]) -> Self {
        let waiting = plans
            .iter()
            .flat_map(|plan| {
                plan.blocked.iter().map(|blocked| Waiting {
                    project: name.clone(),
                    plan_name: plan.name.clone(),
                    plan_title: plan.title.clone(),
                    node_title: blocked.title.clone(),
                    question: plain(&blocked.question),
                })
            })
            .collect();
        let releases = views
            .iter()
            .filter(|v| v.status != ReleaseStatus::Shipped)
            .map(|v| ReleaseLine {
                name: v.release.name.clone(),
                title: v.release.title.clone(),
                status: v.status,
                done: v.done,
                total: v.total,
            })
            .collect();
        Self {
            plans: plans.iter().filter(|p| p.parent.is_none()).count(),
            shipped: views.iter().filter(|v| v.status == ReleaseStatus::Shipped).count(),
            releases,
            waiting,
            name,
            path,
            state: ProjectState::Running,
            codebases: CodebaseStates::new(),
            ssh: Vec::new(),
        }
    }
}

fn status_label(status: ReleaseStatus) -> &'static str {
    match status {
        ReleaseStatus::Planned => "planned",
        ReleaseStatus::InProgress => "in progress",
        ReleaseStatus::Ready => "ready to ship",
        ReleaseStatus::Shipped => "shipped",
    }
}

pub(crate) fn page(cards: &[ProjectCard], registry_error: Option<&str>) -> String {
    let attrs = format!(
        r#" data-init="{}""#,
        esc(&format!("@get('{PROJECTS_ROUTE}/stream', {{retry: 'always', retryMaxCount: {STREAM_RETRY_MAX_COUNT}}})"))
    );
    shell(&Base::root(), "cel projects", &attrs, &fragment(cards, registry_error), NOTIFY_SCRIPT, Section::Projects)
}

/// The part of the page a live update morphs.
pub(crate) fn fragment(cards: &[ProjectCard], registry_error: Option<&str>) -> String {
    let error = registry_error.map_or_else(String::new, |error| {
        format!(r#"<p class="empty" role="alert">The project registry cannot be read: {}</p>"#, esc(error))
    });
    let body = if cards.is_empty() {
        r#"<p class="empty">No projects yet. Run <code>cel init</code> in a repository to add it.</p>"#.to_owned()
    } else {
        format!(r#"<ul class="project-cards">{}</ul>"#, cards.iter().map(card).collect::<String>())
    };
    format!(
        r#"<div id="{PROJECTS_ROOT_ID}"><h1>Projects</h1>{error}{blockers}{body}</div>"#,
        blockers = blockers(cards)
    )
}

/// Every question waiting on the person, whichever project it is in, above the cards.
fn blockers(cards: &[ProjectCard]) -> String {
    let items: String = cards
        .iter()
        .flat_map(|card| card.waiting.iter())
        .map(|w| {
            let base = Base::project(&w.project);
            format!(
                r#"<li data-blocker="{key}" data-question="{question}"><a href="{href}#plan-chat"><strong>{project}</strong> &rsaquo; {plan} &rsaquo; {node}</a><br>{question_text}</li>"#,
                key = esc(&format!("{}/{}/{}", w.project, w.plan_name, w.node_title)),
                question = esc(&w.question),
                href = esc(&plan_href(&base, &w.plan_name)),
                project = esc(&w.project),
                plan = esc(&w.plan_title),
                node = esc(&w.node_title),
                question_text = esc(&w.question),
            )
        })
        .collect();
    if items.is_empty() {
        return String::new();
    }
    format!(
        r#"<section id="blockers" aria-live="polite"><h2>Waiting on you</h2><ul>{items}</ul><button id="notify-enable" type="button" style="display:none">Notify me in the browser</button></section>"#
    )
}

fn card(card: &ProjectCard) -> String {
    let base = Base::project(&card.name);
    let links = format!(
        r#"<p class="project-links"><a href="{}">Diagram</a><a href="{}">Releases</a><a href="{}">Plans</a></p>"#,
        esc(&base.url("/")),
        esc(&base.url(RELEASES_ROUTE)),
        esc(&base.url(PLANS_ROUTE)),
    );
    let detail = match &card.state {
        ProjectState::Failed(error) => {
            let link = if is_access_failure(error) { keys_link() } else { String::new() };
            format!(r#"<p class="empty" role="alert">Could not start: {}{link}</p>"#, esc(error))
        }
        ProjectState::Running => format!(
            "{}{}{}{}<p class=\"muted\">{} plans{}</p>{links}",
            if card.waiting.is_empty() {
                String::new()
            } else {
                format!(r#"<span class="badge blocked">{} waiting on you</span>"#, card.waiting.len())
            },
            ssh_problems(&card.ssh),
            codebases(&card.codebases, &card.ssh),
            releases(&card.releases),
            card.plans,
            if card.shipped == 0 { String::new() } else { format!(", {} releases shipped", card.shipped) },
        ),
    };
    format!(
        r#"<li><strong>{name}</strong><span class="muted">{path}</span>{detail}</li>"#,
        name = esc(&card.name),
        path = esc(&card.path.display().to_string()),
    )
}

/// Characters of a commit id shown, as git abbreviates them.
const SHORT_COMMIT: usize = 7;

/// How a codebase's code stands to the diagram, for a person.
fn diagram_text(diagram: Option<&Freshness>) -> String {
    match diagram {
        None => "diagram not saved from this code yet".to_owned(),
        Some(Freshness::Current | Freshness::Rebased { .. }) => "diagram up to date".to_owned(),
        Some(Freshness::Behind { commits: 1 }) => "1 commit ahead of the diagram".to_owned(),
        Some(Freshness::Behind { commits }) => format!("{commits} commits ahead of the diagram"),
        Some(Freshness::CommitMissing | Freshness::NotInHistory | Freshness::ForeignProject) => {
            "diagram saved from a commit that is not on this branch".to_owned()
        }
        Some(Freshness::Shallow) => "history too short to compare with the diagram".to_owned(),
    }
}

fn keys_link() -> String {
    format!(r#" <a href="{SSH_KEYS_ROUTE}">Add an SSH key</a>"#)
}

/// The project's own repository and its model's, when they could not be pulled. A codebase says so on
/// its own line.
fn ssh_problems(repositories: &[SshRepository]) -> String {
    repositories
        .iter()
        .filter_map(|repository| {
            let what = match repository.holds {
                Holds::Project => "The repository",
                Holds::Model => "The model&#39;s repository",
                Holds::Codebase(_) => return None,
            };
            let Pull::Failed(problem) = &repository.pull else {
                return None;
            };
            let link = if repository.lacks_access() { keys_link() } else { String::new() };
            Some(format!(r#"<p role="alert">{what} could not be pulled: {}{link}</p>"#, esc(problem)))
        })
        .collect()
}

fn codebases(states: &CodebaseStates, ssh: &[SshRepository]) -> String {
    if states.is_empty() {
        return String::new();
    }
    let items: String = states
        .iter()
        .map(|(name, state)| {
            let detail = match state {
                CodebaseState::Pending => r#"<span class="muted">getting the code</span>"#.to_owned(),
                CodebaseState::Ready { branch, commit, diagram, .. } => format!(
                    r#"<span class="muted">{} at <code>{}</code>, {}</span>"#,
                    esc(branch),
                    esc(commit.get(..SHORT_COMMIT).unwrap_or(commit)),
                    esc(&diagram_text(diagram.as_ref()))
                ),
                CodebaseState::Unavailable { .. } => r#"<span class="badge blocked">unavailable</span>"#.to_owned(),
            };
            let problem = state
                .problem()
                .map_or_else(String::new, |problem| format!(r#"<br><span role="alert">{}</span>"#, esc(problem)));
            let needs_key =
                |r: &SshRepository| matches!(&r.holds, Holds::Codebase(of) if of == name) && r.lacks_access();
            let link = if ssh.iter().any(needs_key) { keys_link() } else { String::new() };
            format!("<li>{} {detail}{problem}{link}</li>", esc(name))
        })
        .collect();
    format!(r#"<ul class="project-codebases" aria-label="Codebases">{items}</ul>"#)
}

fn releases(lines: &[ReleaseLine]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let items: String = lines
        .iter()
        .map(|line| {
            format!(
                r#"<li>{title} <span class="badge">{status}</span>{bar}<span class="muted">{done} of {total} tasks done</span></li>"#,
                title = esc(&line.title),
                status = status_label(line.status),
                bar = progress_bar(line.done, line.total),
                done = line.done,
                total = line.total,
            )
        })
        .collect();
    format!(r#"<ul class="project-releases">{items}</ul>"#)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOSTILE: &str = r#"<script>alert(1)</script> "q" 'a' & <img src=x onerror=1>"#;

    fn waiting(project: &str, plan: &str, node: &str) -> Waiting {
        Waiting {
            project: project.to_owned(),
            plan_name: plan.to_owned(),
            plan_title: HOSTILE.to_owned(),
            node_title: node.to_owned(),
            question: HOSTILE.to_owned(),
        }
    }

    fn card_of(name: &str, waiting: Vec<Waiting>) -> ProjectCard {
        ProjectCard {
            name: name.to_owned(),
            path: PathBuf::from("/work").join(name),
            waiting,
            ..ProjectCard::default()
        }
    }

    #[test]
    fn test_blockers_of_every_project_come_first_and_never_collide() {
        let html = fragment(
            &[card_of("api", vec![waiting("api", "p", "n")]), card_of("web", vec![waiting("web", "p", "n")])],
            None,
        );
        assert!(
            html.find("Waiting on you").expect("section") < html.find(r#"<ul class="project-cards">"#).expect("cards")
        );
        assert!(html.contains(r#"data-blocker="api/p/n""#) && html.contains(r#"data-blocker="web/p/n""#));
        assert!(
            html.contains(r#"href="/p/api/plans/p#plan-chat""#) && html.contains(r#"href="/p/web/plans/p#plan-chat""#)
        );
        assert!(!html.contains("<script>alert") && !html.contains("<img"));
        assert!(!fragment(&[card_of("api", Vec::new())], None).contains("Waiting on you"));
    }

    #[test]
    fn test_a_project_that_failed_shows_why_and_a_bad_registry_is_reported() {
        let failed = ProjectCard { state: ProjectState::Failed(HOSTILE.to_owned()), ..card_of("broken", Vec::new()) };
        let html = fragment(&[failed], Some(HOSTILE));
        assert!(html.contains("Could not start") && html.contains("The project registry cannot be read"));
        assert!(!html.contains("<script>alert") && !html.contains("<img"));
        assert!(!html.contains("/p/broken/plans"), "a project that is down has no links");
    }

    #[test]
    fn test_a_card_shows_where_each_codebase_stands() {
        let mut running = card_of("shop", Vec::new());
        assert!(!fragment(std::slice::from_ref(&running), None).contains("project-codebases"));
        let ready = |diagram: Option<Freshness>, problem: Option<&str>| CodebaseState::Ready {
            branch: "main".into(),
            commit: "0123456789".into(),
            diagram,
            problem: problem.map(str::to_owned),
        };
        running.codebases = CodebaseStates::from([
            ("api".into(), ready(Some(Freshness::Behind { commits: 12 }), None)),
            ("docs".into(), CodebaseState::Pending),
            ("ios".into(), CodebaseState::Unavailable { problem: HOSTILE.into() }),
            ("web".into(), ready(None, Some("fetch failed: no route"))),
        ]);
        let html = fragment(&[running], None);
        for needle in [
            r#"<li>api <span class="muted">main at <code>0123456</code>, 12 commits ahead of the diagram</span></li>"#,
            "diagram not saved from this code yet",
            "docs <span class=\"muted\">getting the code",
            "ios <span class=\"badge blocked\">unavailable</span>",
            "fetch failed: no route",
        ] {
            assert!(html.contains(needle), "{needle}: {html}");
        }
        assert!(!html.contains("<script>alert") && !html.contains("<img"));
    }

    #[test]
    fn test_only_what_a_key_may_mend_links_to_the_keys() {
        let refused = "git@host: Permission denied. fatal: Could not read from remote repository.";
        let failed = |holds, problem: &str| SshRepository {
            holds,
            address: "host:acme/app.git".to_owned(),
            pull: Pull::Failed(problem.to_owned()),
        };
        let mut running = card_of("shop", Vec::new());
        running.codebases = ["api", "web"]
            .map(|name| (name.to_owned(), CodebaseState::Unavailable { problem: refused.to_owned() }))
            .into();
        // Only `api` has an SSH address.
        running.ssh = vec![failed(Holds::Codebase("api".to_owned()), refused)];
        let html = fragment(std::slice::from_ref(&running), None);
        assert_eq!(html.matches(r#"href="/ssh-keys""#).count(), 1, "{html}");

        running.codebases.clear();
        running.ssh = vec![failed(Holds::Project, refused), failed(Holds::Model, "main moved")];
        let html = fragment(&[running], None);
        assert!(html.contains("The repository could not be pulled") && html.contains("main moved"), "{html}");
        assert_eq!(html.matches(r#"href="/ssh-keys""#).count(), 1, "{html}");

        let down = ProjectCard { state: ProjectState::Failed(refused.to_owned()), ..card_of("down", Vec::new()) };
        assert!(fragment(&[down], None).contains(r#"href="/ssh-keys""#));
    }

    #[test]
    fn test_empty_page_says_how_to_add_a_project() {
        assert!(fragment(&[], None).contains("cel init"));
    }

    #[test]
    fn test_project_cards_link_into_the_project_and_name_the_release_status() {
        let mut running = card_of("api", Vec::new());
        running.plans = 2;
        running.shipped = 1;
        running.releases =
            vec![ReleaseLine { name: "r".into(), title: "v2".into(), status: ReleaseStatus::Ready, done: 3, total: 3 }];
        let html = fragment(&[running], None);
        for needle in
            ["/p/api/\"", "/p/api/releases\"", "/p/api/plans\"", "ready to ship", "2 plans, 1 releases shipped"]
        {
            assert!(html.contains(needle), "{needle}: {html}");
        }
    }
}
