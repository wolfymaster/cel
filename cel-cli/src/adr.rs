//! `cel adr`: the architecture decision records of the working branch's model, read and added
//! without a server.

use std::fmt::Write as _;
use std::io::Write;

use cel_app::AdrView;
use cel_core::{Adr, NewAdr, adrs, apply_ops};
use serde_json::json;

use crate::cli::{AdrAddArgs, AdrCommand, AdrListArgs, AdrShowArgs, CheckFormat};
use crate::curate::load_project;
use crate::error::Error;
use crate::exit::EXIT_OK;
use crate::repo::Repo;
use crate::{print_json, print_text};

pub fn run(repo: &Repo, command: &AdrCommand, out: &mut dyn Write) -> Result<u8, Error> {
    match command {
        AdrCommand::List(args) => list(repo, args, out),
        AdrCommand::Show(args) => show(repo, args, out),
        AdrCommand::Add(args) => add(repo, args, out),
    }
}

fn list(repo: &Repo, args: &AdrListArgs, out: &mut dyn Write) -> Result<u8, Error> {
    let model = load_project(repo)?.model;
    if let Some(node) = args.node.as_ref().filter(|node| !model.nodes.contains_key(*node)) {
        return Err(cel_core::Error::UnknownNode(node.clone()).into());
    }
    let listed: Vec<Adr> = adrs(&model.nodes, &model.edges)
        .into_values()
        .filter(|adr| args.all || !adr.status.is_retired())
        .filter(|adr| args.node.as_ref().is_none_or(|node| adr.applies_to(&model, node)))
        .collect();
    match args.format {
        CheckFormat::Json => print_json(out, &json!({ "adrs": listed }))?,
        CheckFormat::Text => {
            let text: String = listed.iter().map(|adr| format!("{}\n", line(adr))).collect();
            print_text(out, &text)?;
        }
    }
    Ok(EXIT_OK)
}

fn line(adr: &Adr) -> String {
    format!("{}  {}  {}  {}", adr.id, adr.status.as_str(), adr.decided, adr.title)
}

fn show(repo: &Repo, args: &AdrShowArgs, out: &mut dyn Write) -> Result<u8, Error> {
    let model = load_project(repo)?.model;
    let view = AdrView::of(&adrs(&model.nodes, &model.edges), &args.id)
        .ok_or_else(|| cel_core::Error::UnknownAdr(args.id.clone()))?;
    match args.format {
        CheckFormat::Json => print_json(out, &view)?,
        CheckFormat::Text => print_text(out, &render(&view))?,
    }
    Ok(EXIT_OK)
}

fn render(view: &AdrView) -> String {
    let adr = &view.adr;
    let mut text = format!("{}\n", line(adr));
    // Writing to a String cannot fail.
    for current in &view.current {
        let _ = writeln!(text, "superseded: follow {}  {}", current.id, current.title);
    }
    for (label, body) in [
        ("Decision", &adr.decision),
        ("Reasoning", &adr.reasoning),
        ("Considerations", &adr.considerations),
        ("Assumptions", &adr.assumptions),
        ("Constraints", &adr.constraints),
        ("Verified by", &adr.check),
    ] {
        if !body.is_empty() {
            let _ = writeln!(text, "\n{label}:\n{body}");
        }
    }
    for (label, ids) in [("Governs", &adr.governs), ("Related", &adr.relates)] {
        if !ids.is_empty() {
            let ids: Vec<&str> = ids.iter().map(|id| id.as_str()).collect();
            let _ = writeln!(text, "\n{label}: {}", ids.join(", "));
        }
    }
    if !view.history.is_empty() {
        text.push_str("\nHistory:\n");
        for older in &view.history {
            let _ = writeln!(text, "  {}", line(older));
        }
    }
    text
}

fn add(repo: &Repo, args: &AdrAddArgs, out: &mut dyn Write) -> Result<u8, Error> {
    let project = load_project(repo)?;
    let new = NewAdr {
        title: args.title.clone(),
        decision: args.decision.clone(),
        reasoning: args.reasoning.clone(),
        considerations: args.considerations.clone(),
        assumptions: args.assumptions.clone(),
        constraints: args.constraints.clone(),
        status: args.status,
        severity: args.severity,
        rule: args.rule.clone(),
        governs: args.governs.clone(),
        supersedes: args.supersedes.clone(),
        relates: args.relates.clone(),
    };
    let ids = &project.manifest.conventions().ids;
    let (id, ops) = new.to_ops(&project.model, repo.services().now_millis(), ids)?;
    let next = apply_ops(&project.model, &ops).map_err(|e| e.source)?;
    repo.write_cel(&project.stored, &project.model, &next)?;
    print_text(out, &format!("recorded {id}\n"))?;
    Ok(EXIT_OK)
}
