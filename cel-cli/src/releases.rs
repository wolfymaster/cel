//! `cel releases`: the releases that group plans, read and edited straight in the files the
//! server uses, with no server running. Every change goes through cel-app, which owns the checks.

use std::fmt::Write as _;
use std::io::Write;

use cel_app::{PlanSummary, ReleaseView};
use cel_core::ReleaseOp;
use serde_json::{Value, json};

use crate::cli::{
    CheckFormat, PlanNameArgs, PlansFormatArgs, PlansShowArgs, ReleaseNeedArgs, ReleaseNeedCommand, ReleasesCommand,
    ReleasesCreateArgs, ReleasesLayerArgs,
};
use crate::error::Error;
use crate::exit::EXIT_OK;
use crate::plans::{NO_RELEASE, PlanApp, open_app};
use crate::repo::Repo;
use crate::report::Reporter;
use crate::{print_json, print_text};

/// Spaces added per nesting level in the text views.
const INDENT: &str = "  ";

pub fn run(repo: &Repo, command: &ReleasesCommand, out: &mut dyn Write, reporter: &Reporter) -> Result<u8, Error> {
    let app = open_app(repo, reporter)?;
    match command {
        ReleasesCommand::List(args) => list(&app, args, out),
        ReleasesCommand::Show(args) => show(&app, args, out),
        ReleasesCommand::Create(args) => create(&app, args, out),
        ReleasesCommand::Ship(args) => ship(&app, args, out),
        ReleasesCommand::Delete(args) => delete(&app, args, out),
        ReleasesCommand::Need { command } => need(&app, command, out),
        ReleasesCommand::Layer(args) => layer(&app, args, out),
    }
}

fn list(app: &PlanApp, args: &PlansFormatArgs, out: &mut dyn Write) -> Result<u8, Error> {
    let views = app.list_releases()?;
    match args.format {
        CheckFormat::Json => print_json(out, &json!({ "releases": views.iter().map(view_json).collect::<Vec<_>>() }))?,
        CheckFormat::Text => {
            let mut text = String::new();
            for view in &views {
                render_release(&mut text, view);
                render_plans(&mut text, view, 1);
            }
            print_text(out, &text)?;
        }
    }
    Ok(EXIT_OK)
}

fn show(app: &PlanApp, args: &PlansShowArgs, out: &mut dyn Write) -> Result<u8, Error> {
    let view = app.get_release(&args.name)?;
    match args.format {
        CheckFormat::Json => print_json(out, &view_json(&view))?,
        CheckFormat::Text => {
            let mut text = String::new();
            render_release(&mut text, &view);
            // Writing to a String cannot fail.
            if !view.release.description.is_empty() {
                let _ = writeln!(text, "{}", view.release.description);
            }
            if let Some(layer) = &view.release.layer {
                let _ = writeln!(text, "layer: {layer}");
            }
            let _ = writeln!(text, "plans:");
            render_plans(&mut text, &view, 1);
            if !view.release.needs.is_empty() {
                let _ = writeln!(text, "order:");
                for need in &view.release.needs {
                    let _ = writeln!(text, "{INDENT}{} after {}", need.plan, need.needs);
                }
            }
            print_text(out, &text)?;
        }
    }
    Ok(EXIT_OK)
}

fn render_release(text: &mut String, view: &ReleaseView) {
    // Writing to a String cannot fail.
    let _ = writeln!(
        text,
        "{name}  {status}  {done}/{total}  {title}",
        name = view.release.name,
        status = view.status,
        done = view.done,
        total = view.total,
        title = view.release.title
    );
}

fn render_plans(text: &mut String, view: &ReleaseView, depth: usize) {
    for plan in view.plans.iter().filter(|plan| plan.parent.is_none()) {
        render_plan(text, &view.plans, plan, depth);
    }
}

fn render_plan(text: &mut String, all: &[PlanSummary], plan: &PlanSummary, depth: usize) {
    let mark = if plan.complete { " (complete)" } else { "" };
    let waiting = if plan.blocked.is_empty() { "" } else { " (blocked)" };
    // Writing to a String cannot fail.
    let _ = writeln!(
        text,
        "{indent}{name}  {done}/{total}{mark}{waiting}  {title}",
        indent = INDENT.repeat(depth),
        name = plan.name,
        done = plan.done,
        total = plan.total,
        title = plan.title
    );
    for child in all.iter().filter(|c| c.parent.as_ref().is_some_and(|parent| parent.plan == plan.name)) {
        render_plan(text, all, child, depth + 1);
    }
}

fn view_json(view: &ReleaseView) -> Value {
    let plans: Vec<Value> = view
        .plans
        .iter()
        .map(|plan| {
            json!({
                "name": plan.name,
                "title": plan.title,
                "done": plan.done,
                "total": plan.total,
                "complete": plan.complete,
                "blocked": plan.blocked.len(),
                "parent": plan.parent.as_ref().map(|parent| json!({ "plan": parent.plan, "node": parent.node })),
            })
        })
        .collect();
    json!({
        "release": view.release,
        "status": view.status,
        "progress": { "done": view.done, "total": view.total },
        "plans": plans,
    })
}

fn create(app: &PlanApp, args: &ReleasesCreateArgs, out: &mut dyn Write) -> Result<u8, Error> {
    app.create_release(&args.name, &args.title, &args.description)?;
    print_text(out, &format!("created release {}\n", args.name))?;
    Ok(EXIT_OK)
}

fn ship(app: &PlanApp, args: &PlanNameArgs, out: &mut dyn Write) -> Result<u8, Error> {
    app.ship_release(&args.name)?;
    print_text(out, &format!("shipped {}\n", args.name))?;
    Ok(EXIT_OK)
}

fn delete(app: &PlanApp, args: &PlanNameArgs, out: &mut dyn Write) -> Result<u8, Error> {
    app.delete_release(&args.name)?;
    print_text(out, &format!("deleted release {}\n", args.name))?;
    Ok(EXIT_OK)
}

fn need(app: &PlanApp, command: &ReleaseNeedCommand, out: &mut dyn Write) -> Result<u8, Error> {
    let (args, op, verb) = match command {
        ReleaseNeedCommand::Add(args) => (args, need_op(args, true), "now after"),
        ReleaseNeedCommand::Remove(args) => (args, need_op(args, false), "no longer after"),
    };
    app.update_release(&args.release, &[op])?;
    print_text(out, &format!("{} is {verb} {}\n", args.plan, args.needs))?;
    Ok(EXIT_OK)
}

fn need_op(args: &ReleaseNeedArgs, add: bool) -> ReleaseOp {
    let (plan, needs) = (args.plan.clone(), args.needs.clone());
    if add { ReleaseOp::AddNeed { plan, needs } } else { ReleaseOp::RemoveNeed { plan, needs } }
}

fn layer(app: &PlanApp, args: &ReleasesLayerArgs, out: &mut dyn Write) -> Result<u8, Error> {
    let layer = (args.layer != NO_RELEASE).then(|| args.layer.clone());
    app.update_release(&args.release, &[ReleaseOp::SetLayer { layer: layer.clone() }])?;
    let text = match layer {
        Some(layer) => format!("{} is modelled on layer {layer}\n", args.release),
        None => format!("{} has no layer\n", args.release),
    };
    print_text(out, &text)?;
    Ok(EXIT_OK)
}
