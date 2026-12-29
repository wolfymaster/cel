//! The Decisions pages: a searchable table of the project's architecture decision records, those in
//! force first, and a page for each record with the ones before, after and beside it.
//!
//! Record text is written by agents and people and so is untrusted: every piece goes through `esc`.

use std::cmp::Reverse;

use cel_app::{AdrView, Decisions, HeldAdr};
use cel_core::{Adr, AdrStatus, Check, Id};

use crate::base::Base;
use crate::page::NODE_ROUTE;
use crate::plan_page::{Section, clip, percent_encode, shell};
use crate::render::esc;
use crate::rules_page::rule_link;

pub(crate) const ADRS_ROUTE: &str = "/adrs";
/// Apart from `ADRS_ROUTE` so a cached fragment is never shown as the page, and no record id hides it.
pub(crate) const ADR_ROWS_ROUTE: &str = "/adr-rows";
const SUMMARY_CLIP_CHARS: usize = 160;

/// The page of one record.
pub(crate) fn adr_href(base: &Base, id: &Id) -> String {
    base.url(&format!("{ADRS_ROUTE}/{}", percent_encode(id.as_str())))
}

pub(crate) fn page(base: &Base, decisions: &Decisions, search: &str) -> String {
    let body = if decisions.records.is_empty() {
        r#"<p class="empty">No decisions recorded yet. Agents record them as they are made, or add one with <code>cel adr add</code>.</p>"#.to_owned()
    } else {
        format!(
            r#"<form class="adr-search" role="search" action="{action}" data-on:input__debounce.200ms="{live}"><input type="search" name="q" value="{search}" placeholder="Search decisions" aria-label="Search decisions"><button type="submit">Search</button></form>{table}"#,
            action = base.url(ADRS_ROUTE),
            live = esc(&format!("@get('{}', {{contentType: 'form'}})", base.url(ADR_ROWS_ROUTE))),
            search = esc(search),
            table = table(base, decisions, search),
        )
    };
    shell(base, "cel decisions", "", &format!("<h1>Decisions</h1>{body}"), "", Section::Adrs)
}

/// The part of the page a search replaces.
pub(crate) fn table(base: &Base, decisions: &Decisions, search: &str) -> String {
    let words: Vec<String> = search.split_whitespace().map(str::to_lowercase).collect();
    let mut found: Vec<&HeldAdr> = decisions.records.values().filter(|held| matches(held, decisions, &words)).collect();
    found.sort_by_key(|held| (held.adr.status.is_retired(), Reverse(&held.adr.decided), &held.adr.title));
    let body = if found.is_empty() {
        r#"<p class="empty">No decision matches this search.</p>"#.to_owned()
    } else {
        let rows: String = found.iter().map(|held| row(base, held, decisions)).collect();
        format!(
            r#"<table class="adr-table"><thead><tr><th scope="col">Decision</th><th scope="col">Status</th><th scope="col">Decided</th><th scope="col" class="governs">Governs</th></tr></thead><tbody>{rows}</tbody></table>"#
        )
    };
    format!(
        r#"<div id="adr-list"><p class="muted" role="status">{} of {}</p>{body}</div>"#,
        found.len(),
        decisions.records.len()
    )
}

/// Whether the record holds every word, anywhere in what its page says.
fn matches(held: &HeldAdr, decisions: &Decisions, words: &[String]) -> bool {
    let adr = &held.adr;
    let governed = adr.governs.iter().filter_map(|id| decisions.governed.get(id));
    let texts = [
        adr.id.as_str(),
        &adr.title,
        adr.status.as_str(),
        &adr.decided,
        &adr.decision,
        &adr.reasoning,
        &adr.considerations,
        &adr.assumptions,
        &adr.constraints,
        &adr.check,
    ];
    let all: Vec<&str> =
        texts.into_iter().chain(governed.map(String::as_str)).chain(held.layers.iter().map(String::as_str)).collect();
    let all = all.join("\n").to_lowercase();
    words.iter().all(|word| all.contains(word))
}

fn row(base: &Base, held: &HeldAdr, decisions: &Decisions) -> String {
    let adr = &held.adr;
    let governs = if adr.governs.is_empty() { "Everything".to_owned() } else { governed(base, adr, decisions) };
    format!(
        r#"<tr id="{id}"{class}><td>{link}<div class="muted">{summary}</div></td><td>{status}{layers}</td><td class="fixed">{decided}</td><td class="governs">{governs}</td></tr>"#,
        id = esc(adr.id.as_str()),
        class = retired_class(adr),
        link = record_link(base, adr),
        summary = esc(&clip(&adr.decision, SUMMARY_CLIP_CHARS)),
        status = status_badge(adr.status),
        layers = layer_badges(held),
        decided = esc(&adr.decided),
    )
}

/// The page of the record `id`; `None` when there is no such record.
pub(crate) fn record_page(base: &Base, decisions: &Decisions, id: &Id) -> Option<String> {
    let held = decisions.records.get(id)?;
    let view = decisions.view(id)?;
    let adr = &view.adr;
    let text = |label: &str, body: &str| {
        if body.is_empty() {
            return String::new();
        }
        format!(r#"<h2>{label}</h2><p class="description">{}</p>"#, esc(body))
    };
    let instead: Vec<String> = view.current.iter().map(|adr| record_link(base, adr)).collect();
    let instead = if instead.is_empty() {
        String::new()
    } else {
        format!("<p><strong>No longer in force.</strong> Follow {} instead.</p>", instead.join(", "))
    };
    let governs = if adr.governs.is_empty() { "The whole system".to_owned() } else { governed(base, adr, decisions) };
    let content = format!(
        r#"<article class="adr-record"><p class="crumb"><a href="{list}">All decisions</a></p><h1>{title}</h1><p>{status}{layers} <span class="muted">{decided}</span></p>{instead}{decision}{reasoning}{considerations}{assumptions}{constraints}<h2>Governs</h2><p>{governs}</p><h2>Checked by</h2><p>{check}</p>{others}<p class="muted">{id}</p></article>"#,
        list = base.url(ADRS_ROUTE),
        title = esc(&adr.title),
        status = status_badge(adr.status),
        layers = layer_badges(held),
        decided = esc(&adr.decided),
        decision = text("Decision", &adr.decision),
        reasoning = text("Reasoning", &adr.reasoning),
        considerations = text("Considerations", &adr.considerations),
        assumptions = text("Assumptions", &adr.assumptions),
        constraints = text("Constraints", &adr.constraints),
        check = checked_by(base, &adr.check),
        others = other_records(base, decisions, &view),
        id = esc(id.as_str()),
    );
    Some(shell(base, &format!("{} - cel decisions", adr.title), "", &content, "", Section::Adrs))
}

/// The records before, after and beside this one, each with how it stands to it.
fn other_records(base: &Base, decisions: &Decisions, view: &AdrView) -> String {
    let adr = &view.adr;
    let direct = |ids: &[Id]| -> Vec<&Adr> {
        ids.iter().filter_map(|id| decisions.records.get(id)).map(|held| &held.adr).collect()
    };
    let earlier = view.history.iter().filter(|older| !adr.supersedes.contains(&older.id)).collect();
    let groups = [
        ("Superseded by", direct(&adr.superseded_by)),
        ("Would be superseded by", decisions.replacing_soon(&adr.id)),
        ("Supersedes", direct(&adr.supersedes)),
        ("Earlier history", earlier),
        ("Related", decisions.related(&adr.id)),
    ];
    let rows: String = groups
        .iter()
        .flat_map(|(relation, records)| records.iter().map(move |adr| (relation, adr)))
        .map(|(relation, adr)| {
            format!(
                r#"<tr{}><td class="fixed">{relation}</td><td>{}</td><td>{}</td><td class="fixed">{}</td></tr>"#,
                retired_class(adr),
                record_link(base, adr),
                status_badge(adr.status),
                esc(&adr.decided)
            )
        })
        .collect();
    if rows.is_empty() {
        return String::new();
    }
    format!(
        r#"<h2>Other decisions</h2><table class="adr-table"><thead><tr><th scope="col">Relation</th><th scope="col">Decision</th><th scope="col">Status</th><th scope="col">Decided</th></tr></thead><tbody>{rows}</tbody></table>"#
    )
}

fn record_link(base: &Base, adr: &Adr) -> String {
    format!(r#"<a href="{}">{}</a>"#, esc(&adr_href(base, &adr.id)), esc(&adr.title))
}

fn governed(base: &Base, adr: &Adr, decisions: &Decisions) -> String {
    let links: Vec<String> = adr
        .governs
        .iter()
        .map(|id| {
            let name = decisions.governed.get(id).map_or(id.as_str(), String::as_str);
            let href = base.url(&format!("{NODE_ROUTE}{}", percent_encode(id.as_str())));
            format!(r#"<a href="{}">{}</a>"#, esc(&href), esc(name))
        })
        .collect();
    links.join(", ")
}

fn checked_by(base: &Base, check: &str) -> String {
    match check.parse() {
        Ok(Check::Rule(rule)) => format!("The rule {}", rule_link(base, &rule)),
        Ok(Check::Manual) => "People, by hand".to_owned(),
        _ if check.is_empty() => "People, by hand".to_owned(),
        _ => esc(check),
    }
}

fn retired_class(adr: &Adr) -> &'static str {
    if adr.status.is_retired() { r#" class="retired""# } else { "" }
}

fn status_badge(status: AdrStatus) -> String {
    let class = match status {
        AdrStatus::Proposed => " in-progress",
        AdrStatus::Accepted => " done",
        AdrStatus::Rejected | AdrStatus::Superseded => "",
    };
    format!(r#"<span class="badge{class}">{}</span>"#, status.as_str())
}

fn layer_badges(held: &HeldAdr) -> String {
    let badge = |layer: &String| format!(r#" <span class="badge in-progress">on layer {}</span>"#, esc(layer));
    held.layers.iter().map(badge).collect()
}
