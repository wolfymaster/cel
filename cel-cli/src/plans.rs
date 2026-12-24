//! `cel plans`: the plans an agent keeps while it works, read and edited straight in the files the
//! server uses, with no server running. The checks on nesting live in cel-app; every
//! change here goes through it.

use std::fmt::Write as _;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use cel_app::{
    App, AppConfig, ChatInbox, ChatScope, InMemoryLayerStore, NeverMerged, OsEntropy, PlanParent, PlanStore, PlanTree,
    SystemClock,
};
use cel_core::{Author, Plan, PlanNode, PlanNodeId, PlanNodeKind, PlanOp};
use serde_json::{Value, json};

use crate::cli::{
    CheckFormat, PlanNameArgs, PlansCommand, PlansCreateArgs, PlansDecideArgs, PlansFormatArgs, PlansLinkArgs,
    PlansMoveArgs, PlansShowArgs, PlansUnlinkArgs, PlansWaitArgs,
};
use crate::error::Error;
use crate::exit::EXIT_OK;
use crate::narrate;
use crate::repo::Repo;
use crate::report::Reporter;
use crate::{print_json, print_text};

pub(crate) type PlanApp = App<SystemClock, OsEntropy>;

/// Spaces added per nesting level in the text views.
const INDENT: &str = "  ";
/// How often `plans wait` looks for a reply.
const WAIT_POLL: Duration = Duration::from_secs(1);

pub fn run(repo: &Repo, command: &PlansCommand, out: &mut dyn Write, reporter: &Reporter) -> Result<u8, Error> {
    let app = open_app(repo, reporter)?;
    match command {
        PlansCommand::List(args) => list(&app, args, out),
        PlansCommand::Show(args) => show(&app, args, out),
        PlansCommand::Tree(args) => tree(&app, args, out),
        PlansCommand::Create(args) => create(&app, args, out),
        PlansCommand::Link(args) => link(&app, args, out),
        PlansCommand::Unlink(args) => unlink(&app, args, out),
        PlansCommand::Move(args) => move_plan(&app, args, out),
        PlansCommand::Decide(args) => decide(&app, args, out),
        PlansCommand::Wait(args) => wait(&app, args, out),
    }
}

/// The plans and releases of `repo`, wherever its model store keeps them.
pub(crate) fn open_plans(repo: &Repo, reporter: &Reporter) -> Result<PlanStore, Error> {
    let (plans, left) = PlanStore::open(&**repo.store(), &repo.cel_repo().common_git_dir()?)?;
    for left in left {
        reporter.warn(&format!("{left} in the git directory was not copied to the store, which has a different one"));
    }
    Ok(plans)
}

/// An app whose only job is the plan store; it has no layers and no model.
pub(crate) fn open_app(repo: &Repo, reporter: &Reporter) -> Result<PlanApp, Error> {
    let app = App::new(
        Arc::new(InMemoryLayerStore::new()),
        Arc::new(NeverMerged),
        SystemClock::new()?,
        OsEntropy::new()?,
        AppConfig::default(),
    )?;
    Ok(app.with_plans(open_plans(repo, reporter)?))
}

fn node_id(raw: &str) -> Result<PlanNodeId, Error> {
    PlanNodeId::new(raw).map_err(|e| Error::App(e.into()))
}

fn list(app: &PlanApp, args: &PlansFormatArgs, out: &mut dyn Write) -> Result<u8, Error> {
    let mut trees = Vec::new();
    for summary in app.list_plans()?.into_iter().filter(|summary| summary.parent.is_none()) {
        trees.push(app.plan_tree(&summary.name)?);
    }
    match args.format {
        CheckFormat::Json => print_json(out, &json!({ "plans": trees.iter().map(tree_json).collect::<Vec<_>>() }))?,
        CheckFormat::Text => {
            let mut text = String::new();
            for tree in &trees {
                render_tree(&mut text, tree, 0, None);
            }
            print_text(out, &text)?;
        }
    }
    Ok(EXIT_OK)
}

fn tree(app: &PlanApp, args: &PlanNameArgs, out: &mut dyn Write) -> Result<u8, Error> {
    let mut text = String::new();
    render_tree(&mut text, &app.plan_tree(&args.name)?, 0, None);
    print_text(out, &text)?;
    Ok(EXIT_OK)
}

fn render_tree(text: &mut String, tree: &PlanTree, depth: usize, node: Option<&PlanNodeId>) {
    let mark = if tree.complete { " (complete)" } else { "" };
    let via = node.map(|node| format!("{node} -> ")).unwrap_or_default();
    // Writing to a String cannot fail.
    let _ = writeln!(
        text,
        "{indent}{via}{name}  {done}/{total}{mark}  {title}",
        indent = INDENT.repeat(depth),
        name = tree.name,
        done = tree.done,
        total = tree.total,
        title = tree.title
    );
    for child in &tree.children {
        render_tree(text, &child.plan, depth + 1, Some(&child.node_id));
    }
}

fn tree_json(tree: &PlanTree) -> Value {
    let children: Vec<Value> =
        tree.children.iter().map(|child| json!({ "node": child.node_id, "plan": tree_json(&child.plan) })).collect();
    json!({
        "name": tree.name,
        "title": tree.title,
        "done": tree.done,
        "total": tree.total,
        "complete": tree.complete,
        "children": children,
    })
}

fn parent_json(parent: Option<&PlanParent>) -> Value {
    json!(parent.map(|parent| json!({ "plan": parent.plan, "node": parent.node })))
}

fn show(app: &PlanApp, args: &PlansShowArgs, out: &mut dyn Write) -> Result<u8, Error> {
    let plan = app.get_plan(&args.name)?;
    let tree = app.plan_tree(&args.name)?;
    let parent = app.plan_parent(&args.name)?;
    match args.format {
        CheckFormat::Json => {
            let (done, total) = plan.progress();
            let ready: Vec<&str> = plan.ready().iter().map(|node| node.id.as_str()).collect();
            let children: Vec<Value> = tree
                .children
                .iter()
                .map(|child| {
                    json!({
                        "node": child.node_id,
                        "name": child.plan.name,
                        "title": child.plan.title,
                        "done": child.plan.done,
                        "total": child.plan.total,
                        "complete": child.plan.complete,
                    })
                })
                .collect();
            print_json(
                out,
                &json!({
                    "plan": plan,
                    "ready": ready,
                    "progress": { "done": done, "total": total },
                    "children": children,
                    "parent": parent_json(parent.as_ref()),
                }),
            )?;
        }
        CheckFormat::Text => print_text(out, &render_plan(&plan, &tree, parent.as_ref()))?,
    }
    Ok(EXIT_OK)
}

fn render_plan(plan: &Plan, tree: &PlanTree, parent: Option<&PlanParent>) -> String {
    let (done, total) = plan.progress();
    let mut text = format!("{}  {}\n", plan.name, plan.title);
    // Writing to a String cannot fail.
    let _ = writeln!(text, "progress: {done}/{total}");
    if let Some(parent) = parent {
        let _ = writeln!(text, "child plan of: {} (task {})", parent.plan, parent.node);
    }
    if !plan.description.is_empty() {
        let _ = writeln!(text, "{}", plan.description);
    }
    let ready: Vec<&str> = plan.ready().iter().map(|node| node.id.as_str()).collect();
    let _ = writeln!(text, "ready: {}", if ready.is_empty() { "nothing".to_owned() } else { ready.join(", ") });
    text.push_str("nodes:\n");
    for node in &plan.nodes {
        render_node(&mut text, node, tree);
    }
    text.push_str("edges:\n");
    for edge in &plan.edges {
        let option = edge.option.as_ref().map(|option| format!("  [{option}]")).unwrap_or_default();
        let _ = writeln!(text, "{INDENT}{} -> {}{option}", edge.from, edge.to);
    }
    text
}

fn render_node(text: &mut String, node: &PlanNode, tree: &PlanTree) {
    let kind = match node.kind {
        PlanNodeKind::Task => "",
        PlanNodeKind::Decision => " (decision)",
        PlanNodeKind::Start | PlanNodeKind::Complete => " (fixed)",
    };
    // Writing to a String cannot fail.
    let _ = writeln!(text, "{INDENT}{}{kind}  {}  {}", node.id, node.status, node.title);
    let deeper = INDENT.repeat(2);
    for option in &node.options {
        let taken = if node.decision.as_ref() == Some(&option.id) { "  <- taken" } else { "" };
        let _ = writeln!(text, "{deeper}option {}: {}{taken}", option.id, option.label);
    }
    for reference in &node.refs {
        let symbol = reference.symbol.as_ref().map(|symbol| format!(" {symbol}")).unwrap_or_default();
        let _ = writeln!(text, "{deeper}ref: {}{symbol}", reference.path);
    }
    if let Some(link) = &node.layer_link {
        let _ = writeln!(text, "{deeper}layer: {} / {}", link.layer, link.node);
    }
    for adr in &node.adrs {
        let _ = writeln!(text, "{deeper}adr: {adr}");
    }
    if let Some(child) = tree.children.iter().find(|child| child.node_id == node.id) {
        let _ = writeln!(
            text,
            "{deeper}child plan: {}  {}/{}{}",
            child.plan.name,
            child.plan.done,
            child.plan.total,
            if child.plan.complete { " (complete)" } else { "" }
        );
    }
}

fn create(app: &PlanApp, args: &PlansCreateArgs, out: &mut dyn Write) -> Result<u8, Error> {
    match (&args.parent, &args.node) {
        (Some(plan), Some(node)) => {
            let parent = PlanParent { plan: plan.clone(), node: node_id(node)? };
            app.create_child_plan(&parent, &args.name, &args.title, &args.description)?;
            print_text(out, &format!("created {} under {plan} task {node}\n", args.name))?;
        }
        _ => match &args.release {
            Some(release) => {
                app.create_release_plan(release, &args.name, &args.title, &args.description)?;
                print_text(out, &format!("created {} in release {release}\n", args.name))?;
            }
            None => {
                app.create_plan(&args.name, &args.title, &args.description)?;
                print_text(out, &format!("created {}\n", args.name))?;
            }
        },
    }
    Ok(EXIT_OK)
}

fn link(app: &PlanApp, args: &PlansLinkArgs, out: &mut dyn Write) -> Result<u8, Error> {
    let op = PlanOp::LinkPlan { id: node_id(&args.node)?, plan: Some(args.plan.clone()) };
    app.apply_plan_ops(&args.name, &[op])?;
    print_text(out, &format!("linked {} under {} task {}\n", args.plan, args.name, args.node))?;
    Ok(EXIT_OK)
}

/// The word that takes a plan out of its release, or a release off its layer.
pub(crate) const NO_RELEASE: &str = "none";

fn move_plan(app: &PlanApp, args: &PlansMoveArgs, out: &mut dyn Write) -> Result<u8, Error> {
    let release = (args.release != NO_RELEASE).then(|| args.release.clone());
    app.apply_plan_ops(&args.name, &[PlanOp::SetRelease { release: release.clone() }])?;
    let text = match release {
        Some(release) => format!("moved {} into release {release}\n", args.name),
        None => format!("{} is in no release\n", args.name),
    };
    print_text(out, &text)?;
    Ok(EXIT_OK)
}

fn decide(app: &PlanApp, args: &PlansDecideArgs, out: &mut dyn Write) -> Result<u8, Error> {
    let op = PlanOp::Decide { id: node_id(&args.node)?, option: node_id(&args.option)? };
    app.apply_plan_ops(&args.name, &[op])?;
    print_text(out, &format!("decided {} in {}: {}\n", args.node, args.name, args.option))?;
    Ok(EXIT_OK)
}

fn wait(app: &PlanApp, args: &PlansWaitArgs, out: &mut dyn Write) -> Result<u8, Error> {
    let scope = match (&args.name, &args.release) {
        (Some(name), _) => ChatScope::Plan(name.clone()),
        (None, Some(release)) => ChatScope::Release(release.clone()),
        (None, None) => ChatScope::All,
    };
    let inbox = match &args.server {
        Some(server) => narrate::wait_for_reply(server, &scope)?,
        None => {
            let mut inbox = app.plan_inbox(&scope)?;
            while inbox.messages.is_empty() && !inbox.complete {
                std::thread::sleep(WAIT_POLL);
                inbox = app.plan_inbox(&scope)?;
            }
            inbox
        }
    };
    match args.format {
        CheckFormat::Json => {
            print_json(out, &json!({ "messages": inbox.messages, "confirm": inbox.confirmation() }))?;
        }
        CheckFormat::Text => print_text(out, &narrate::sanitize(&render_inbox(&inbox)))?,
    }
    Ok(EXIT_OK)
}

fn render_inbox(inbox: &ChatInbox) -> String {
    if inbox.messages.is_empty() {
        return "nothing to wait for: every plan is complete\n".to_owned();
    }
    let mut text = String::new();
    for line in &inbox.messages {
        let (message, context) = (&line.message, &line.context);
        let node = message.node.as_ref().map(|node| format!(" {node}")).unwrap_or_default();
        // Writing to a String cannot fail.
        let _ = writeln!(text, "{}{node} #{}: {}", line.plan, message.id, message.text);
        if let Some(asked) = &message.question {
            let _ = writeln!(text, "  answers: {asked}");
        }
        for earlier in context.thread.iter().filter(|earlier| Some(&earlier.text) != message.question.as_ref()) {
            let who = match earlier.author {
                Author::User => "person",
                Author::Agent => "agent",
            };
            let _ = writeln!(text, "  earlier, {who} #{}: {}", earlier.id, earlier.text);
        }
    }
    let _ = writeln!(
        text,
        "answer each with plan_chat say and reply_to its number; mark as read with confirm {}",
        json!(inbox.confirmation())
    );
    text
}

fn unlink(app: &PlanApp, args: &PlansUnlinkArgs, out: &mut dyn Write) -> Result<u8, Error> {
    let op = PlanOp::LinkPlan { id: node_id(&args.node)?, plan: None };
    app.apply_plan_ops(&args.name, &[op])?;
    print_text(out, &format!("unlinked {} task {}\n", args.name, args.node))?;
    Ok(EXIT_OK)
}
