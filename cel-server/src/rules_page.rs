//! The Rules pages: a searchable table of the project's architecture rules, and a page for each with
//! what it flags and a form to change it. A rule applies to everybody at once, so the form only
//! offers to save what was previewed.
//!
//! Rule and node text is written by agents and people and so is untrusted: every piece goes through
//! `esc`.

use std::collections::{BTreeMap, BTreeSet};

use cel_app::RuleView;
use cel_core::{ADR_KIND, Id, Model, NewRule, Ref, RuleDef, RuleName};
use serde_json::{Value, json};

use crate::adr_page::adr_href;
use crate::base::Base;
use crate::page::NODE_ROUTE;
use crate::plan_page::{Section, percent_encode, shell};
use crate::render::esc;

pub(crate) const RULES_ROUTE: &str = "/rules";
/// Apart from `RULES_ROUTE` so a cached fragment is never shown as the page, and no rule name hides it.
pub(crate) const RULE_ROWS_ROUTE: &str = "/rule-rows";
pub(crate) const NEW_RULE_ROUTE: &str = "/new-rule";
pub(crate) const RULE_PREVIEW_ROUTE: &str = "/rule-preview";
pub(crate) const RULE_SAVE_ROUTE: &str = "/rule-save";

const NOT_OWNED: &str = r#"<p class="muted">These rules are kept with the project's code. To change one, edit its file in <code>.cel/rules/</code> and commit it.</p>"#;
const EDGE_FILTER: &str = "edge-filter";
/// Empty rows for conditions the form offers beside those filled in.
const SPARE_CLAUSES: usize = 1;

/// A kind of rule as the form offers it.
struct Kind {
    id: &'static str,
    label: &'static str,
    /// The lists of globs it takes: each field with what it means.
    lists: &'static [(&'static str, &'static str)],
}

/// Every kind of rule, in words, with the lists it takes. Must match `cel_core::RuleSpec`.
const KINDS: [Kind; 9] = [
    Kind { id: EDGE_FILTER, label: "Connections that must not exist", lists: &[] },
    Kind { id: "service-has-area", label: "Every service belongs to an area", lists: &[] },
    Kind { id: "single-writer", label: "Only one service writes to each store", lists: &[] },
    Kind { id: "max-children", label: "No box holds too many others", lists: &[] },
    Kind { id: "containment-acyclic", label: "No box sits inside itself", lists: &[] },
    Kind { id: "service-depends-acyclic", label: "No service depends on itself through others", lists: &[] },
    Kind {
        id: "forbid-imports",
        label: "Imports that must not exist",
        lists: &[("paths", "In files matching"), ("specifiers", "Imports matching")],
    },
    Kind {
        id: "forbid-cross-imports",
        label: "Files that must not import each other",
        lists: &[("from", "Files matching"), ("into", "Must not import files matching")],
    },
    Kind {
        id: "forbid-string-literals",
        label: "Text that must not appear in the code",
        lists: &[("patterns", "Text matching"), ("allowed_in", "Except in files matching")],
    },
];

const CROSS_SERVICE: &str = "cross_service";
/// The conditions of an `edge-filter` clause, in words. Must match `cel_core::Clause`.
const CLAUSE_FIELDS: [(&str, &str); 8] = [
    ("edge_kind", "Kind of connection"),
    ("src_under", "From inside"),
    ("dst_under", "To inside"),
    ("src_owner", "From service"),
    ("dst_owner", "To service"),
    ("dst_kind", "To kind of box"),
    ("dst_area", "To area"),
    (CROSS_SERVICE, "Between services"),
];

/// The two clause lists of an `edge-filter`, in words.
const CLAUSE_LISTS: [(&str, &str); 2] =
    [("when", "Flag a connection when all of this holds"), ("unless", "Except when all of this holds")];

fn rule_href(base: &Base, name: &RuleName) -> String {
    base.url(&format!("{RULES_ROUTE}/{name}"))
}

pub(crate) fn rule_link(base: &Base, name: &RuleName) -> String {
    format!(r#"<a href="{}">{name}</a>"#, esc(&rule_href(base, name)))
}

pub(crate) fn page(base: &Base, rules: &[RuleView], search: &str, owned: bool) -> String {
    let add = if owned {
        format!(r#"<p><a href="{}">Add a rule</a></p>"#, base.url(NEW_RULE_ROUTE))
    } else {
        NOT_OWNED.to_owned()
    };
    let body = if rules.is_empty() {
        r#"<p class="empty">No architecture rules yet. A rule flags what must not happen, such as one service reading another's database.</p>"#.to_owned()
    } else {
        format!(
            r#"<form class="adr-search" role="search" action="{action}" data-on:input__debounce.200ms="{live}"><input type="search" name="q" value="{search}" placeholder="Search rules" aria-label="Search rules"><button type="submit">Search</button></form>{table}"#,
            action = base.url(RULES_ROUTE),
            live = esc(&format!("@get('{}', {{contentType: 'form'}})", base.url(RULE_ROWS_ROUTE))),
            search = esc(search),
            table = table(base, rules, search),
        )
    };
    shell(base, "cel rules", "", &format!("<h1>Rules</h1>{add}{body}"), "", Section::Rules)
}

/// The part of the page a search replaces. Rules that flag something come first.
pub(crate) fn table(base: &Base, rules: &[RuleView], search: &str) -> String {
    let words: Vec<String> = search.split_whitespace().map(str::to_lowercase).collect();
    let mut found: Vec<&RuleView> = rules.iter().filter(|view| matches(view, &words)).collect();
    found.sort_by_key(|view| (is_clean(view), view.rule.name()));
    let body = if found.is_empty() {
        r#"<p class="empty">No rule matches this search.</p>"#.to_owned()
    } else {
        let rows: String = found.iter().map(|view| row(base, view)).collect();
        format!(
            r#"<table class="adr-table"><thead><tr><th scope="col">Rule</th><th scope="col">Severity</th><th scope="col">Flags now</th></tr></thead><tbody>{rows}</tbody></table>"#
        )
    };
    format!(r#"<div id="rule-list"><p class="muted" role="status">{} of {}</p>{body}</div>"#, found.len(), rules.len())
}

fn is_clean(view: &RuleView) -> bool {
    view.violations.is_empty() && view.problems.is_empty()
}

fn matches(view: &RuleView, words: &[String]) -> bool {
    let text = format!("{} {}", json!(view.rule), kind_label(&view.rule)).to_lowercase();
    words.iter().all(|word| text.contains(word))
}

fn row(base: &Base, view: &RuleView) -> String {
    format!(
        r#"<tr><td>{link}<div class="muted">{message}</div></td><td>{severity}</td><td>{state}</td></tr>"#,
        link = rule_link(base, view.rule.name()),
        message = esc(view.rule.message()),
        severity = view.rule.severity(),
        state = state_badge(view),
    )
}

fn state_badge(view: &RuleView) -> String {
    if !view.problems.is_empty() {
        return r#"<span class="badge blocked">names a missing box</span>"#.to_owned();
    }
    if view.needs_source {
        return r#"<span class="muted">not checked here</span>"#.to_owned();
    }
    match flagged(view).len() {
        0 => r#"<span class="badge done">nothing</span>"#.to_owned(),
        n => format!(r#"<span class="badge blocked">{n}</span>"#),
    }
}

/// What the rule flags, once however many nodes link to it.
fn flagged(view: &RuleView) -> BTreeSet<(&[Ref], &str)> {
    view.violations.iter().map(|v| (v.element_refs.as_slice(), v.message.as_str())).collect()
}

fn kind_label(rule: &RuleDef) -> String {
    let kind = json!(rule.spec())["kind"].as_str().unwrap_or_default().to_owned();
    KINDS.iter().find(|known| known.id == kind).map_or(kind, |known| known.label.to_owned())
}

/// What the form carries to show that this very rule was previewed.
fn fingerprint(rule: &RuleDef) -> String {
    json!(rule).to_string()
}

/// What the form sent or shows, by input name. A clause field is `when.<row>.<field>`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RuleForm(BTreeMap<String, String>);

impl RuleForm {
    pub(crate) fn new(fields: Vec<(String, String)>) -> Self {
        Self(fields.into_iter().collect())
    }

    fn blank() -> Self {
        Self::new(vec![
            ("new".into(), "1".into()),
            ("severity".into(), "must".into()),
            ("kind".into(), EDGE_FILTER.into()),
        ])
    }

    fn of(rule: &RuleDef) -> Self {
        let mut fields = BTreeMap::new();
        let mut set = |key: &str, value: &Value| {
            let text = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
            fields.insert(key.to_owned(), text);
        };
        let json = json!(rule);
        for key in ["name", "severity", "message", "codebase"] {
            if let Some(value) = json.get(key) {
                set(key, value);
            }
        }
        for (key, value) in json["spec"].as_object().into_iter().flatten() {
            match value.as_array() {
                Some(clauses) if clauses.iter().all(Value::is_object) => {
                    for (at, clause) in clauses.iter().enumerate() {
                        for (field, value) in clause.as_object().into_iter().flatten() {
                            set(&format!("{key}.{at}.{field}"), value);
                        }
                    }
                }
                Some(globs) => {
                    let lines: Vec<&str> = globs.iter().filter_map(Value::as_str).collect();
                    set(key, &Value::from(lines.join("\n")));
                }
                None => set(key, value),
            }
        }
        Self(fields)
    }

    fn get(&self, key: &str) -> &str {
        self.0.get(key).map_or("", |value| value.trim())
    }

    pub(crate) fn is_new(&self) -> bool {
        !self.get("new").is_empty()
    }

    /// Whether `rule` is what the person was last shown the effect of.
    pub(crate) fn was_previewed(&self, rule: &RuleDef) -> bool {
        self.get("previewed") == fingerprint(rule)
    }

    /// The filled-in rows of a clause list, in order.
    fn clauses(&self, list: &str) -> Vec<BTreeMap<&str, &str>> {
        let mut rows: BTreeMap<usize, BTreeMap<&str, &str>> = BTreeMap::new();
        for (key, value) in &self.0 {
            let mut parts = key.splitn(3, '.');
            let (name, row, field) = (parts.next(), parts.next().and_then(|row| row.parse().ok()), parts.next());
            if let (true, Some(row), Some(field), false) = (name == Some(list), row, field, value.trim().is_empty()) {
                rows.entry(row).or_default().insert(field, value.trim());
            }
        }
        rows.into_values().collect()
    }

    /// The rule the form describes, or what is wrong with it. Fields of kinds other than the chosen
    /// one are left out.
    pub(crate) fn rule(&self) -> Result<NewRule, String> {
        let kind = self.get("kind");
        let mut spec = json!({ "kind": kind });
        if kind == EDGE_FILTER {
            for (list, _) in CLAUSE_LISTS {
                let clause = |fields: BTreeMap<&str, &str>| -> Value {
                    let value = |(field, text): (&str, &str)| match (field, text.parse::<bool>()) {
                        (CROSS_SERVICE, Ok(crosses)) => (field.to_owned(), Value::from(crosses)),
                        _ => (field.to_owned(), Value::from(text)),
                    };
                    Value::Object(fields.into_iter().map(value).collect())
                };
                spec[list] = self.clauses(list).into_iter().map(clause).collect();
            }
        }
        for (field, _) in KINDS.iter().filter(|known| known.id == kind).flat_map(|known| known.lists) {
            spec[*field] = self.get(field).lines().map(str::trim).filter(|line| !line.is_empty()).collect();
        }
        let codebase = Some(self.get("codebase")).filter(|name| !name.is_empty());
        RuleName::new(self.get("name")).map_err(|e| e.to_string())?;
        serde_json::from_value(json!({
            "name": self.get("name"),
            "severity": self.get("severity"),
            "message": self.get("message"),
            "spec": spec,
            "codebase": codebase,
        }))
        .map_err(|e| e.to_string())
    }
}

/// What the page says about the rule in the form.
pub(crate) enum Outcome {
    /// Nothing was asked yet.
    Blank,
    /// The rule as it is stored.
    Stored(RuleView),
    Previewed(RuleView),
    /// Asked to save something other than what was last previewed.
    PreviewedAgain(RuleView),
    Saved(RuleView),
    Refused(String),
}

pub(crate) fn new_page(base: &Base, model: &Model, owned: bool) -> String {
    let body = if owned { editor(base, model, &RuleForm::blank(), &Outcome::Blank) } else { NOT_OWNED.to_owned() };
    let content = format!(r#"<article class="adr-record">{}<h1>New rule</h1>{body}</article>"#, crumb(base));
    shell(base, "New rule - cel rules", "", &content, "", Section::Rules)
}

pub(crate) fn rule_page(base: &Base, model: &Model, view: RuleView, owned: bool) -> String {
    let rule = &view.rule;
    let links: Vec<String> = view.linked_from.iter().map(|id| node_link(base, model, id)).collect();
    let links = if links.is_empty() {
        String::new()
    } else {
        format!("<p>Checks {}, whose severity is used when it has one.</p>", links.join(", "))
    };
    let title = format!("{} - cel rules", rule.name());
    let head = format!("{}<h1>{}</h1>{links}", crumb(base), rule.name());
    let body = if owned {
        editor(base, model, &RuleForm::of(rule), &Outcome::Stored(view))
    } else {
        let definition = serde_json::to_string_pretty(rule).unwrap_or_else(|e| e.to_string());
        format!(
            r#"<p>{severity}: {message}</p>{found}<h2>Definition</h2><pre>{definition}</pre>{NOT_OWNED}"#,
            severity = rule.severity(),
            message = esc(rule.message()),
            found = effect(base, model, "Flags now", &view),
            definition = esc(&definition),
        )
    };
    shell(base, &title, "", &format!(r#"<article class="adr-record">{head}{body}</article>"#), "", Section::Rules)
}

fn crumb(base: &Base) -> String {
    format!(r#"<p class="crumb"><a href="{}">All rules</a></p>"#, base.url(RULES_ROUTE))
}

/// The form with what came of it: the part of the page a preview or a save replaces.
pub(crate) fn editor(base: &Base, model: &Model, form: &RuleForm, outcome: &Outcome) -> String {
    // A saved rule is no longer new, whatever the form it came from said.
    let is_new = form.is_new() && !matches!(outcome, Outcome::Saved(_));
    let name = esc(form.get("name"));
    let name = if is_new {
        format!(
            r#"<input type="hidden" name="new" value="1"><label>Name <input name="name" value="{name}" placeholder="only-api-reads-orders" maxlength="64" autocomplete="off"></label>"#
        )
    } else {
        format!(r#"<input type="hidden" name="name" value="{name}">"#)
    };
    let severity =
        options(&[("must", "Must: never allowed"), ("should", "Should: needs a good reason")], form.get("severity"));
    let kinds: Vec<(&str, &str)> = KINDS.iter().map(|kind| (kind.id, kind.label)).collect();
    let lists: String = KINDS.iter().filter(|kind| !kind.lists.is_empty()).map(|kind| globs_html(form, kind)).collect();
    format!(
        concat!(
            r#"<div id="rule-editor"><form class="rule-form" data-on:submit__prevent="{preview}">{name}"#,
            r#"<label>Message <input name="message" value="{message}" placeholder="What is wrong when this is flagged" autocomplete="off"></label>"#,
            r#"<label>Severity <select name="severity">{severity}</select></label>"#,
            r#"<label>Checks <select name="kind" data-bind:rule-kind>{kinds}</select></label>"#,
            r#"<div data-show="$ruleKind === '{edge_filter}'">{clauses}</div>{lists}"#,
            r#"<button type="submit">Preview</button>{outcome}</form>{nodes}</div>"#,
        ),
        preview = esc(&post(base, RULE_PREVIEW_ROUTE)),
        name = name,
        message = esc(form.get("message")),
        severity = severity,
        kinds = options(&kinds, form.get("kind")),
        edge_filter = EDGE_FILTER,
        clauses = clauses_html(form),
        lists = lists,
        outcome = outcome_html(base, model, outcome),
        nodes = node_choices(model),
    )
}

fn post(base: &Base, route: &str) -> String {
    format!("@post('{}', {{contentType: 'form'}})", base.url(route))
}

fn options(choices: &[(&str, &str)], chosen: &str) -> String {
    let option = |(value, label): &(&str, &str)| {
        let selected = if *value == chosen { " selected" } else { "" };
        format!(r#"<option value="{value}"{selected}>{label}</option>"#)
    };
    choices.iter().map(option).collect()
}

fn clauses_html(form: &RuleForm) -> String {
    let mut out = String::from(
        r#"<p class="muted">Fill in only what matters; boxes are named by their id. Each group is one case, and any of them is enough. Preview adds an empty group when you need another.</p>"#,
    );
    for (list, label) in CLAUSE_LISTS {
        let mut rows = form.clauses(list);
        rows.resize(rows.len() + SPARE_CLAUSES, BTreeMap::new());
        for (at, row) in rows.iter().enumerate() {
            let fields: String = CLAUSE_FIELDS
                .iter()
                .map(|(field, label)| {
                    let (name, value) = (format!("{list}.{at}.{field}"), row.get(field).copied().unwrap_or_default());
                    if *field == CROSS_SERVICE {
                        let choices = options(&[("", "Either"), ("true", "Yes"), ("false", "No")], value);
                        return format!(r#"<label>{label} <select name="{name}">{choices}</select></label>"#);
                    }
                    let nodes = if field.ends_with("_under") || field.ends_with("_owner") {
                        r#" list="rule-nodes""#
                    } else {
                        ""
                    };
                    format!(
                        r#"<label>{label} <input name="{name}" value="{}"{nodes} autocomplete="off"></label>"#,
                        esc(value)
                    )
                })
                .collect();
            out.push_str(&format!(r#"<fieldset class="clause"><legend>{label}</legend>{fields}</fieldset>"#));
        }
    }
    out
}

/// The lists of one kind that reads source files.
fn globs_html(form: &RuleForm, kind: &Kind) -> String {
    let areas: String = kind
        .lists
        .iter()
        .map(|(field, label)| {
            format!(r#"<label>{label} <textarea name="{field}" rows="3">{}</textarea></label>"#, esc(form.get(field)))
        })
        .collect();
    let codebase = esc(form.get("codebase"));
    format!(
        concat!(
            r#"<fieldset data-show="$ruleKind === '{kind}'" data-attr:disabled="$ruleKind !== '{kind}'">{areas}"#,
            r#"<label>Only in codebase <input name="codebase" value="{codebase}" placeholder="every codebase" autocomplete="off"></label>"#,
            r#"<p class="muted">One pattern a line; <code>*</code> stands for anything, slashes too.</p></fieldset>"#,
        ),
        kind = kind.id,
        areas = areas,
        codebase = codebase,
    )
}

fn node_choices(model: &Model) -> String {
    let choice =
        |node: &cel_core::Node| format!(r#"<option value="{}">{}</option>"#, esc(node.id.as_str()), esc(&node.name));
    format!(r#"<datalist id="rule-nodes">{}</datalist>"#, model.nodes.values().map(choice).collect::<String>())
}

fn outcome_html(base: &Base, model: &Model, outcome: &Outcome) -> String {
    let (note, title, view, save) = match outcome {
        Outcome::Blank => return String::new(),
        Outcome::Refused(why) => return format!(r#"<p class="bad" role="alert">{}</p>"#, esc(why)),
        Outcome::Stored(view) => (String::new(), "Flags now", view, false),
        Outcome::Saved(view) => {
            let link = rule_link(base, view.rule.name());
            (format!(r#"<p role="status"><strong>Saved.</strong> {link} is now checked for everyone.</p>"#), "Flags now", view, false)
        }
        Outcome::Previewed(view) => (String::new(), "Would flag", view, true),
        Outcome::PreviewedAgain(view) => (
            r#"<p class="bad" role="alert">The rule changed after the preview, so it was not saved. This is what it would flag now.</p>"#.to_owned(),
            "Would flag",
            view,
            true,
        ),
    };
    let save = if save {
        format!(
            r#"<input type="hidden" name="previewed" value="{previewed}"><p><button type="button" data-on:click="{save}">Save rule</button> <span class="muted">It applies to everyone at once.</span></p>"#,
            previewed = esc(&fingerprint(&view.rule)),
            save = esc(&post(base, RULE_SAVE_ROUTE)),
        )
    } else {
        String::new()
    };
    format!("{note}{}{save}", effect(base, model, title, view))
}

/// What the rule flags in `model`.
fn effect(base: &Base, model: &Model, title: &str, view: &RuleView) -> String {
    let problems: String =
        view.problems.iter().map(|problem| format!(r#"<p class="bad">{}</p>"#, esc(problem))).collect();
    if view.needs_source {
        return format!(
            r#"<h2>{title}</h2>{problems}<p>This rule reads source files, which are not checked here. <code>cel check --rules</code> does that.</p>"#
        );
    }
    let found = flagged(view);
    if found.is_empty() {
        return format!(r#"<h2>{title}</h2>{problems}<p class="empty">Nothing in the diagram.</p>"#);
    }
    let items: String = found
        .iter()
        .map(|(elements, _)| {
            let named: Vec<String> = elements.iter().map(|element| element_html(base, model, element)).collect();
            format!("<li>{}</li>", named.join(", "))
        })
        .collect();
    format!(r#"<h2>{title} ({})</h2>{problems}<ul class="rule-flags">{items}</ul>"#, found.len())
}

fn element_html(base: &Base, model: &Model, element: &Ref) -> String {
    match element {
        Ref::Node(id) | Ref::Machine(id) => node_link(base, model, id),
        Ref::Edge(id) => model.edges.get(id).map_or_else(
            || esc(id.as_str()),
            |edge| {
                format!(
                    r#"{} &rarr; {} <span class="muted">{}</span>"#,
                    node_link(base, model, &edge.from),
                    node_link(base, model, &edge.to),
                    esc(edge.kind.as_str())
                )
            },
        ),
    }
}

fn node_link(base: &Base, model: &Model, id: &Id) -> String {
    let node = model.nodes.get(id);
    let href = match node {
        Some(node) if node.kind.as_str() == ADR_KIND => adr_href(base, id),
        _ => base.url(&format!("{NODE_ROUTE}{}", percent_encode(id.as_str()))),
    };
    format!(r#"<a href="{}">{}</a>"#, esc(&href), esc(node.map_or(id.as_str(), |node| &node.name)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(spec: Value, codebase: Option<&str>) -> RuleDef {
        let engine = if codebase.is_some() { "imports" } else { "predicate" };
        let mut text = json!({
            "format": 1, "name": "r", "engine": engine, "severity": "should", "message": "m", "spec": spec
        });
        if let Some(codebase) = codebase {
            text["codebase"] = codebase.into();
        }
        RuleDef::from_json("test", &text.to_string()).expect("rule")
    }

    #[test]
    fn test_rule_form_round_trips_every_kind() {
        let cases = [
            rule(
                json!({"kind": "edge-filter", "when": [
                    {"edge_kind": "reads", "src_under": "a", "dst_under": "b", "cross_service": true},
                    {"src_owner": "a", "dst_owner": "b", "dst_kind": "store", "dst_area": "x", "cross_service": false},
                ], "unless": [{"src_under": "c"}]}),
                None,
            ),
            rule(json!({"kind": "service-has-area"}), None),
            rule(json!({"kind": "single-writer"}), None),
            rule(json!({"kind": "max-children"}), None),
            rule(json!({"kind": "containment-acyclic"}), None),
            rule(json!({"kind": "service-depends-acyclic"}), None),
            rule(json!({"kind": "forbid-imports", "paths": ["a/*", "b/*"], "specifiers": ["x"]}), Some("api")),
            rule(json!({"kind": "forbid-cross-imports", "from": ["a"], "into": ["b"]}), Some("api")),
            rule(json!({"kind": "forbid-string-literals", "patterns": ["a"], "allowed_in": ["b"]}), Some("api")),
        ];
        assert_eq!(cases.len(), KINDS.len());
        for rule in cases {
            let back = RuleForm::of(&rule).rule().expect("rule");
            assert_eq!(&back.spec, rule.spec());
            assert_eq!((back.name.as_str(), back.message.as_str(), back.severity), ("r", "m", rule.severity()));
            assert_eq!(back.codebase.as_deref(), rule.codebase());
        }
    }

    #[test]
    fn test_rule_form_ignores_blank_rows_and_says_what_is_wrong() {
        let form = |fields: &[(&str, &str)]| {
            RuleForm::new(fields.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect())
        };
        let base = [("name", "r"), ("severity", "must"), ("message", "m"), ("kind", EDGE_FILTER)];
        let filled = [&base[..], &[("when.0.edge_kind", " "), ("when.7.edge_kind", "reads"), ("paths", "x")]].concat();
        let spec = json!(form(&filled).rule().expect("rule").spec);
        assert_eq!(spec, json!({"kind": "edge-filter", "when": [{"edge_kind": "reads"}], "unless": []}));

        let bad = [&base[1..], &[("name", "Not A Name")]].concat();
        assert!(form(&bad).rule().expect_err("name").contains("Not A Name"));
        let bad = [&base[..], &[("when.0.src_under", "no such id!")]].concat();
        assert!(form(&bad).rule().is_err());
        let bad = [&base[..3], &[("kind", "nope")]].concat();
        assert!(form(&bad).rule().is_err());
    }
}
