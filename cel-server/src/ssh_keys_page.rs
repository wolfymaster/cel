//! The SSH keys page: the private keys the server pulls with, and how the repositories with an SSH
//! address stand.
//!
//! A private key only ever travels to the server: nothing here renders one, not even the key a
//! refused form carried. Names, addresses and what git said are untrusted, so they go through `esc`.

use cel_app::{StoredKey, is_access_failure};

use crate::base::Base;
use crate::page::js_literal;
use crate::plan_page::{STREAM_RETRY_MAX_COUNT, Section, shell};
use crate::render::esc;

pub(crate) const SSH_KEYS_ROUTE: &str = "/ssh-keys";

/// What a project reads from a repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Holds {
    Project,
    Codebase(String),
    Model,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Pull {
    /// Not tried yet, or still going on.
    Pending,
    Done,
    Failed(String),
}

/// A repository with an SSH address, or one a project could not start without.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SshRepository {
    pub holds: Holds,
    /// Fit to show; empty when the project never started, so nothing but its error is known.
    pub address: String,
    pub pull: Pull,
}

impl SshRepository {
    /// Whether another key may be what it needs.
    pub(crate) fn lacks_access(&self) -> bool {
        matches!(&self.pull, Pull::Failed(problem) if is_access_failure(problem))
    }
}

/// What came of the last change to the keys.
pub(crate) enum Outcome {
    Nothing,
    Added {
        name: String,
        /// Repositories that failed are being pulled again.
        retrying: bool,
    },
    Removed,
    Refused(String),
}

/// `keys` is `None` on a server without a directory to keep them in.
pub(crate) fn page(keys: Option<&[StoredKey]>, projects: &[(String, Vec<SshRepository>)]) -> String {
    let attrs = format!(
        r#" data-init="{}""#,
        esc(&format!("@get('{SSH_KEYS_ROUTE}/stream', {{retry: 'always', retryMaxCount: {STREAM_RETRY_MAX_COUNT}}})"))
    );
    let content = format!("{}{}", keys_fragment(keys, &Outcome::Nothing), repositories_fragment(projects));
    shell(&Base::root(), "cel SSH keys", &attrs, &content, "", Section::SshKeys)
}

/// The keys and the form for another one: what a change answers with.
pub(crate) fn keys_fragment(keys: Option<&[StoredKey]>, outcome: &Outcome) -> String {
    let Some(keys) = keys else {
        return r#"<div id="ssh-keys"><h1>SSH keys</h1><p class="empty">This server cannot keep keys: it was started without a data directory. It uses the SSH setup of the user it runs as.</p></div>"#.to_owned();
    };
    let list = if keys.is_empty() {
        r#"<p class="empty">No keys yet.</p>"#.to_owned()
    } else {
        format!(r#"<ul class="project-cards">{}</ul>"#, keys.iter().map(key_html).collect::<String>())
    };
    format!(
        concat!(
            r#"<div id="ssh-keys"><h1>SSH keys</h1>"#,
            r#"<p class="description">The server tries these keys by itself on every repository with an SSH address. You do not have to say which key belongs where.</p>"#,
            r#"<p class="description"><strong>This server has no sign-in.</strong> Anyone who can open this page can pull with these keys, and add or remove them. If this server is set up to push layers, they can also push new branches with a key that may write. Otherwise use a key that can only read.</p>"#,
            r#"{outcome}{list}{form}</div>"#,
        ),
        outcome = outcome_html(outcome),
        list = list,
        form = form_html(keys.len()),
    )
}

fn outcome_html(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Nothing => String::new(),
        Outcome::Added { name, retrying } => format!(
            r#"<p role="status"><strong>{} is stored.</strong>{}</p>"#,
            esc(name),
            if *retrying { " Pulling the repositories that failed again; see below." } else { "" }
        ),
        Outcome::Removed => r#"<p role="status">The key is removed.</p>"#.to_owned(),
        Outcome::Refused(why) => format!(r#"<p class="bad" role="alert">{}</p>"#, esc(why)),
    }
}

fn key_html(key: &StoredKey) -> String {
    let question =
        js_literal(&format!("Remove the key {}? Repositories only it can open will no longer be pulled.", key.name));
    format!(
        concat!(
            r#"<li class="rule-form"><strong>{name}</strong><span class="muted">{fingerprint}</span>"#,
            r#"<label>Public key, to give to the host <input readonly value="{public_key}"></label>"#,
            r#"<button type="button" data-on:click="{copy}">Copy public key</button> "#,
            r#"<button type="button" data-on:click="confirm({question}) &amp;&amp; @post('{route}/remove?id={id}')">Remove</button></li>"#,
        ),
        name = esc(&key.name),
        fingerprint = esc(&key.fingerprint),
        public_key = esc(&key.public_key),
        // Selecting and copying works on a plain http address too, where navigator.clipboard is absent.
        copy = esc(
            "const box = el.previousElementSibling.querySelector('input'); box.focus(); box.select(); document.execCommand('copy'); el.textContent = 'Copied'"
        ),
        question = question,
        route = SSH_KEYS_ROUTE,
        id = esc(&key.id()),
    )
}

/// The ids of the boxes carry how many keys are stored: once a key is added the page library sees
/// other boxes and puts in empty ones, while after a refusal it leaves what was typed.
fn form_html(stored: usize) -> String {
    let read_file = format!(
        "evt.target.files[0]?.text().then((text) => {{ document.getElementById('ssh-key-text-{stored}').value = text }})"
    );
    format!(
        concat!(
            r#"<form id="ssh-key-form-{stored}" class="rule-form ssh-key-form" autocomplete="off" data-on:submit__prevent="@post('{route}', {{contentType: 'form'}})">"#,
            r#"<h2>Add a key</h2>"#,
            r#"<label>Name <input id="ssh-key-name-{stored}" name="name" maxlength="64" placeholder="What you will know it by" autocomplete="off" required></label>"#,
            r#"<label>Private key file <input id="ssh-key-file-{stored}" type="file" data-on:change="{read_file}"></label>"#,
            r#"<label>Or paste the private key <textarea id="ssh-key-text-{stored}" name="key" rows="6" spellcheck="false" autocomplete="off" autocapitalize="off" required></textarea></label>"#,
            r#"<p class="muted">A key with a passphrase cannot be used, because nobody is there to type it in. The page never shows a private key again once it is stored.</p>"#,
            r#"<button type="submit">Store key</button></form>"#,
        ),
        stored = stored,
        route = SSH_KEYS_ROUTE,
        read_file = esc(&read_file),
    )
}

/// How each repository with an SSH address stands: the part a live update morphs.
pub(crate) fn repositories_fragment(projects: &[(String, Vec<SshRepository>)]) -> String {
    let items: String = projects
        .iter()
        .flat_map(|(project, repositories)| repositories.iter().map(move |repository| (project, repository)))
        .map(|(project, repository)| {
            let holds = match &repository.holds {
                Holds::Project => "its own repository".to_owned(),
                Holds::Codebase(name) => format!("codebase {}", esc(name)),
                Holds::Model => "where its model is kept".to_owned(),
            };
            let (badge, problem) = match &repository.pull {
                Pull::Pending => (r#"<span class="badge">pulling</span>"#, String::new()),
                Pull::Done => (r#"<span class="badge done">pulled</span>"#, String::new()),
                Pull::Failed(problem) => (
                    r#"<span class="badge blocked">could not be pulled</span>"#,
                    format!(r#"<br><span role="alert">{}</span>"#, esc(problem)),
                ),
            };
            format!(
                "<li><strong>{}</strong> {holds} <code>{}</code> {badge}{problem}</li>",
                esc(project),
                esc(&repository.address)
            )
        })
        .collect();
    let body = if items.is_empty() {
        r#"<p class="empty">No project has a repository with an SSH address.</p>"#.to_owned()
    } else {
        format!(r#"<ul class="project-codebases">{items}</ul>"#)
    };
    format!(r#"<section id="ssh-repositories"><h2>Repositories with an SSH address</h2>{body}</section>"#)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOSTILE: &str = r#"<script>alert(1)</script> "q" 'a'"#;

    fn key(name: &str) -> StoredKey {
        StoredKey {
            name: name.to_owned(),
            fingerprint: "SHA256:ab/c+d".to_owned(),
            public_key: "ssh-ed25519 AAAA".to_owned(),
            added_at: 1,
        }
    }

    #[test]
    fn test_a_key_is_listed_with_its_public_half_and_a_removal_that_asks_first() {
        let html = keys_fragment(Some(&[key(HOSTILE)]), &Outcome::Nothing);
        for needle in ["SHA256:ab/c+d", r#"value="ssh-ed25519 AAAA""#, "confirm(", "/ssh-keys/remove?id=ab_c-d"] {
            assert!(html.contains(needle), "{needle}: {html}");
        }
        assert!(html.contains("no sign-in") && !html.contains("<script>alert"), "{html}");
    }

    #[test]
    fn test_the_boxes_are_other_ones_only_after_a_key_was_added() {
        let boxes = |keys: &[StoredKey], outcome| keys_fragment(Some(keys), &outcome);
        let refused = boxes(&[], Outcome::Refused(HOSTILE.to_owned()));
        assert!(refused.contains(r#"id="ssh-key-text-0""#) && refused.contains(r#"role="alert""#), "{refused}");
        assert!(!refused.contains("<script>alert"));
        let added = boxes(&[key("laptop")], Outcome::Added { name: "laptop".to_owned(), retrying: true });
        assert!(added.contains(r#"id="ssh-key-text-1""#) && added.contains("Pulling"), "{added}");
    }

    #[test]
    fn test_a_server_that_cannot_keep_keys_offers_no_form() {
        let html = page(None, &[]);
        assert!(html.contains("cannot keep keys") && !html.contains("<form"), "{html}");
    }

    #[test]
    fn test_every_ssh_repository_says_how_it_stands() {
        let repository = |holds, pull| SshRepository { holds, address: "host:acme/app.git".to_owned(), pull };
        let html = repositories_fragment(&[(
            "shop".to_owned(),
            vec![
                repository(Holds::Project, Pull::Done),
                repository(Holds::Codebase("api".to_owned()), Pull::Failed(HOSTILE.to_owned())),
                repository(Holds::Model, Pull::Pending),
            ],
        )]);
        for needle in ["its own repository", "codebase api", "where its model", "could not be pulled", ">pulled<"] {
            assert!(html.contains(needle), "{needle}: {html}");
        }
        assert!(!html.contains("<script>alert"));
        assert!(repositories_fragment(&[("shop".to_owned(), Vec::new())]).contains("No project has"));
    }
}
