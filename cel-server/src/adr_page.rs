//! The Decisions page: every architecture decision record of the project, those in force first and
//! the retired ones below as history.
//!
//! Record text is written by agents and people and so is untrusted: every piece goes through `esc`.

use std::collections::BTreeMap;

use cel_core::{Adr, AdrStatus, Id};

use crate::base::Base;
use crate::page::NODE_ROUTE;
use crate::plan_page::{Section, percent_encode, shell};
use crate::render::esc;

pub(crate) const ADRS_ROUTE: &str = "/adrs";

/// A record and, when the base does not hold it yet, the layer that adds it.
pub(crate) struct Listed {
    pub adr: Adr,
    pub layer: Option<String>,
}

/// The page address of one record: the page scrolls to it.
pub(crate) fn adr_href(base: &Base, id: &Id) -> String {
    format!("{}#{id}", base.url(ADRS_ROUTE))
}

pub(crate) fn page(base: &Base, records: &[Listed]) -> String {
    let titles: BTreeMap<&Id, &str> = records.iter().map(|r| (&r.adr.id, r.adr.title.as_str())).collect();
    let (retired, standing): (Vec<&Listed>, Vec<&Listed>) = records.iter().partition(|r| r.adr.status.is_retired());
    let cards = |list: &[&Listed]| list.iter().map(|r| card(base, r, &titles)).collect::<String>();
    let body = if records.is_empty() {
        r#"<p class="empty">No decisions recorded yet. Agents record them as they are made, or add one with <code>cel adr add</code>.</p>"#.to_owned()
    } else {
        format!(r#"<ul class="release-cards">{}</ul>"#, cards(&standing))
    };
    let history = if retired.is_empty() {
        String::new()
    } else {
        format!(r#"<h2>History</h2><ul class="release-cards">{}</ul>"#, cards(&retired))
    };
    let content = format!("<h1>Decisions</h1>{body}{history}");
    shell(base, "cel decisions", "", &content, "", Section::Adrs)
}

fn status_badge(status: AdrStatus) -> String {
    let class = match status {
        AdrStatus::Proposed => " in-progress",
        AdrStatus::Accepted => " done",
        AdrStatus::Rejected | AdrStatus::Superseded => "",
    };
    format!(r#"<span class="badge{class}">{}</span>"#, status.as_str())
}

fn card(base: &Base, record: &Listed, titles: &BTreeMap<&Id, &str>) -> String {
    let adr = &record.adr;
    let text = |label: &str, body: &str| {
        if body.is_empty() {
            String::new()
        } else {
            format!(r#"<h3>{label}</h3><p class="description">{}</p>"#, esc(body))
        }
    };
    let list = |label: &str, ids: &[Id], href: &dyn Fn(&Id) -> String| {
        if ids.is_empty() {
            return String::new();
        }
        let links: Vec<String> = ids
            .iter()
            .map(|id| {
                let name = titles.get(id).copied().unwrap_or(id.as_str());
                format!(r#"<a href="{}">{}</a>"#, esc(&href(id)), esc(name))
            })
            .collect();
        format!("<p>{label}: {}</p>", links.join(", "))
    };
    let to_record = |id: &Id| adr_href(base, id);
    let to_node = |id: &Id| base.url(&format!("{NODE_ROUTE}{}", percent_encode(id.as_str())));
    let layer = record.layer.as_ref().map_or_else(String::new, |layer| {
        format!(r#" <span class="badge in-progress">on layer {}</span>"#, esc(layer))
    });
    format!(
        r#"<li class="release-card" id="{id}"><strong>{title}</strong><div class="muted">{id} &middot; {decided}</div><p>{status}{layer}</p>{superseded_by}{decision}{reasoning}{considerations}{assumptions}{constraints}{verified}{governs}{supersedes}{relates}</li>"#,
        id = esc(adr.id.as_str()),
        title = esc(&adr.title),
        decided = esc(&adr.decided),
        status = status_badge(adr.status),
        superseded_by = list("Superseded by", &adr.superseded_by, &to_record),
        decision = text("Decision", &adr.decision),
        reasoning = text("Reasoning", &adr.reasoning),
        considerations = text("Considerations", &adr.considerations),
        assumptions = text("Assumptions", &adr.assumptions),
        constraints = text("Constraints", &adr.constraints),
        verified = text("Verified by", &adr.check),
        governs = list("Governs", &adr.governs, &to_node),
        supersedes = list("Supersedes", &adr.supersedes, &to_record),
        relates = list("Related", &adr.relates, &to_record),
    )
}
