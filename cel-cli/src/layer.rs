//! `cel layer`: layers created, checked, abandoned, deleted and expired straight in the model's
//! store, for CI that has no running server. Every command that changes a layer first brings the
//! store's remote records in and afterwards sends its own, so the layer is shared the way a push
//! shares it.

use std::io::{IsTerminal, Write};
use std::sync::Arc;

use cel_app::{
    App, AppConfig, CodebaseCheckouts, DirSource, LayerGcConfig, LayerGcReport, LayerOrigin, LayerRecord, LayerStore,
    ModelSource, NeverMerged, OsEntropy, Services, scopes_in,
};
use cel_core::{Clock, Layer, LifecycleEvent, LifecycleState, Model, apply_raw_ops, deserialize_cel, diff, merge};
use serde::Serialize;

use crate::check::{self, CheckMode};
use crate::cli::{CheckFormat, LayerCheckArgs, LayerCommand, LayerGcArgs, LayerNameArgs, LayerUpsertArgs};
use crate::curate::load_project;
use crate::curation::{Summary, counts};
use crate::error::Error;
use crate::exit::{EXIT_FINDINGS, EXIT_OK};
use crate::narrate::{CLIENT_NAME, NarrateConfig, TextSource, read_text};
use crate::repo::Repo;
use crate::report::Reporter;
use crate::rules::RuleSelection;
use crate::{print_json, print_text};

/// What a layer command did to the layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerAction {
    Created,
    Updated,
    Unchanged,
    Abandoned,
    AlreadyAbandoned,
    Deleted,
    /// The layer's changes were folded into the model and the layer marked merged.
    Promoted,
    AlreadyMerged,
    /// There was no such layer to delete.
    Absent,
}

/// The result of `upsert`, `abandon` and `delete`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LayerOutcome {
    pub layer: String,
    pub action: LayerAction,
    /// The layer's lifecycle state afterwards; `None` once it is gone.
    pub state: Option<LifecycleState>,
    /// Whether a description was written by this run.
    pub described: bool,
    /// What `promote` changed in the model; absent for every other command.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folded: Option<Summary>,
}

impl LayerAction {
    /// The word JSON and text output use.
    fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Updated => "updated",
            Self::Unchanged => "unchanged",
            Self::Abandoned => "abandoned",
            Self::AlreadyAbandoned => "already_abandoned",
            Self::Deleted => "deleted",
            Self::Promoted => "promoted",
            Self::AlreadyMerged => "already_merged",
            Self::Absent => "absent",
        }
    }
}

impl LayerOutcome {
    fn render_text(&self) -> String {
        let state = self.state.map(|state| format!(" ({state})")).unwrap_or_default();
        let described = if self.described { ", description set" } else { "" };
        let folded = self.folded.as_ref().map_or_else(String::new, |s| {
            format!(
                "; model: nodes +{} ~{} -{}, edges +{} ~{} -{}",
                s.nodes.added, s.nodes.modified, s.nodes.removed, s.edges.added, s.edges.modified, s.edges.removed
            )
        });
        format!("layer {} {}{state}{described}{folded}\n", self.layer, self.action.as_str())
    }
}

/// The app's clock is the store's, so a layer's timestamps and the store's agree.
#[derive(Clone)]
struct ServicesClock(Services);

impl Clock for ServicesClock {
    fn now_millis(&self) -> u64 {
        self.0.now_millis()
    }
}

pub fn run(repo: &Repo, command: &LayerCommand, out: &mut dyn Write, reporter: &Reporter) -> Result<u8, Error> {
    match command {
        LayerCommand::Upsert(args) => outcome(out, upsert(repo, args, reporter)?, args.format),
        LayerCommand::Check(args) => check_layer(repo, args, out, reporter),
        LayerCommand::Abandon(args) => outcome(out, abandon(repo, args, reporter)?, args.format),
        LayerCommand::Promote(args) => outcome(out, promote(repo, args, reporter)?, args.format),
        LayerCommand::Delete(args) => outcome(out, delete(repo, args, reporter)?, args.format),
        LayerCommand::Gc(args) => gc(repo, args, out),
    }
}

fn outcome(out: &mut dyn Write, outcome: LayerOutcome, format: CheckFormat) -> Result<u8, Error> {
    match format {
        CheckFormat::Json => print_json(out, &outcome)?,
        CheckFormat::Text => print_text(out, &outcome.render_text())?,
    }
    Ok(EXIT_OK)
}

/// Brings the remote's layer records level with the local ones, so a layer another machine made
/// is visible. A record both sides changed is left as it is here, and said so.
fn fetch_records(repo: &Repo, reporter: &Reporter) -> Result<(), Error> {
    let Some(remote) = repo.store().remote() else {
        return Ok(());
    };
    remote.fetch()?;
    for (record, reason) in remote.advance_records(repo.narration())?.diverged {
        reporter.warn(&format!("layer record {record} was left as it is here: {reason:?}"));
    }
    Ok(())
}

/// Sends the records this run changed. A record another writer got to first is refused (exit 1):
/// run the command again and it starts from theirs.
fn send_records(repo: &Repo) -> Result<(), Error> {
    let Some(remote) = repo.store().remote() else {
        return Ok(());
    };
    let receipt = remote.push_records()?;
    if receipt.warnings.is_empty() {
        return Ok(());
    }
    Err(Error::Refused(format!("the layer was not shared: {}", receipt.warnings.join("; "))))
}

/// An app over the store's layers whose base is the working branch's model.
fn open_app(repo: &Repo) -> Result<App<ServicesClock, OsEntropy>, Error> {
    let files = repo.working_cel()?.ok_or_else(|| Error::NoCel(repo.toplevel().display().to_string()))?;
    let app = App::new(
        repo.store().layer_store()?,
        Arc::new(NeverMerged),
        ServicesClock(repo.services().clone()),
        OsEntropy::new()?,
        AppConfig::default(),
    )?;
    app.set_base_cel(deserialize_cel(&files)?.cel)?;
    Ok(app)
}

fn read_input(source: &TextSource) -> Result<String, Error> {
    let stdin = std::io::stdin();
    let is_terminal = stdin.is_terminal();
    read_text(source, &mut stdin.lock(), is_terminal, NarrateConfig::default().max_text_bytes)
}

/// The model the layer should hold, from `--from` or `--ops`; `None` when neither is given.
fn requested_model(app: &App<ServicesClock, OsEntropy>, args: &LayerUpsertArgs) -> Result<Option<Model>, Error> {
    if let Some(dir) = &args.from {
        return Ok(Some(DirSource::new(dir).load()?));
    }
    let Some(path) = &args.ops else {
        return Ok(None);
    };
    let text = read_input(&TextSource::File(path.clone()))?;
    let ops: Vec<serde_json::Value> =
        serde_json::from_str(&text).map_err(|source| Error::BadJson { path: path.display().to_string(), source })?;
    Ok(Some(apply_raw_ops(&app.base(), &ops).map_err(cel_app::Error::from)?))
}

fn stored(store: &dyn LayerStore, name: &str) -> Result<LayerRecord, Error> {
    Ok(store.get(name)?.ok_or_else(|| cel_app::Error::UnknownLayer(name.to_owned()))?)
}

pub fn upsert(repo: &Repo, args: &LayerUpsertArgs, reporter: &Reporter) -> Result<LayerOutcome, Error> {
    let description = args.description_source().map(|source| read_input(&source)).transpose()?;
    fetch_records(repo, reporter)?;
    let app = open_app(repo)?;
    let model = requested_model(&app, args)?;
    let store = repo.store().layer_store()?;
    let name = args.name.as_str();
    let action = match (store.get(name)?, &model) {
        (None, None) => {
            app.create_layer(name)?;
            LayerAction::Created
        }
        (None, Some(model)) => {
            app.create_layer(name)?;
            app.replace_layer_model(name, model)?;
            LayerAction::Created
        }
        (Some(_), None) => LayerAction::Unchanged,
        (Some(record), Some(model)) => {
            if record.origin == LayerOrigin::Branch || !app.is_editable(name)? {
                return Err(Error::Refused(format!(
                    "layer {name} is {} and takes no new content; delete it to start over",
                    if record.origin == LayerOrigin::Branch { "read from a branch" } else { record.state.as_str() }
                )));
            }
            if record.changes == diff(&app.base(), model) {
                LayerAction::Unchanged
            } else {
                app.replace_layer_model(name, model)?;
                LayerAction::Updated
            }
        }
    };
    if let Some(text) = &description {
        app.set_layer_description(name, text, CLIENT_NAME)?;
    }
    send_records(repo)?;
    Ok(LayerOutcome {
        layer: args.name.clone(),
        action,
        state: Some(stored(store.as_ref(), name)?.state),
        described: description.is_some(),
        folded: None,
    })
}

fn check_layer(repo: &Repo, args: &LayerCheckArgs, out: &mut dyn Write, reporter: &Reporter) -> Result<u8, Error> {
    fetch_records(repo, reporter)?;
    let selection = args.rules.clone().flatten().unwrap_or(RuleSelection::All);
    let report =
        check::check_layers(repo, reporter, std::slice::from_ref(&args.name), &selection, None, CheckMode::Standard)?;
    match args.format {
        CheckFormat::Json => print_json(out, &report)?,
        CheckFormat::Text => print_text(out, &report.render_text())?,
    }
    Ok(if report.passes() { EXIT_OK } else { EXIT_FINDINGS })
}

pub fn abandon(repo: &Repo, args: &LayerNameArgs, reporter: &Reporter) -> Result<LayerOutcome, Error> {
    fetch_records(repo, reporter)?;
    let store = repo.store().layer_store()?;
    let name = args.name.as_str();
    let action = if stored(store.as_ref(), name)?.state == LifecycleState::Abandoned {
        LayerAction::AlreadyAbandoned
    } else {
        match open_app(repo)?.transition(name, LifecycleEvent::Abandon) {
            Ok(_) => LayerAction::Abandoned,
            Err(e @ cel_app::Error::Core(_)) => return Err(Error::Refused(e.to_string())),
            Err(e) => return Err(e.into()),
        }
    };
    send_records(repo)?;
    Ok(LayerOutcome {
        layer: args.name.clone(),
        action,
        state: Some(LifecycleState::Abandoned),
        described: false,
        folded: None,
    })
}

/// Looks again at the linked branches of the codebases in this repository. Those of the others stay
/// as they were last seen, by the server or by a run there.
fn refresh_branches(repo: &Repo, reporter: &Reporter) -> Result<(), Error> {
    let app = open_app(repo)?;
    let listed = app.codebases();
    let checkouts = CodebaseCheckouts::new(repo.cel_repo().clone(), None);
    for scope in scopes_in(repo.cel_repo(), &listed)? {
        if let Some(codebase) = scope.codebase() {
            for (branch, error) in app.refresh_branches(&checkouts.code_of(&listed, Some(codebase))?)? {
                reporter.warn(&format!("could not look at branch {} of codebase {codebase}: {error}", branch.branch));
            }
        }
    }
    Ok(())
}

pub fn promote(repo: &Repo, args: &LayerNameArgs, reporter: &Reporter) -> Result<LayerOutcome, Error> {
    fetch_records(repo, reporter)?;
    let store = repo.store().layer_store()?;
    let name = args.name.as_str();
    refresh_branches(repo, reporter)?;
    let record = stored(store.as_ref(), name)?;
    let outcome = |action, folded| LayerOutcome {
        layer: args.name.clone(),
        action,
        state: Some(LifecycleState::Merged),
        described: false,
        folded,
    };
    match (record.state, record.origin) {
        (LifecycleState::Merged, _) => return Ok(outcome(LayerAction::AlreadyMerged, None)),
        (LifecycleState::Abandoned, _) => {
            return Err(Error::Refused(format!("layer {name} is abandoned, so there is nothing to promote")));
        }
        (_, LayerOrigin::Branch) => {
            return Err(Error::Refused(format!("layer {name} mirrors a branch: its model arrives with the branch")));
        }
        _ => {}
    }
    let waiting: Vec<String> =
        record.branches.iter().filter(|b| !b.merged).map(|b| format!("{} {}", b.codebase, b.branch)).collect();
    if !waiting.is_empty() {
        // What was just seen of the branches here is what the next promotion elsewhere builds on.
        send_records(repo)?;
        return Err(Error::Refused(format!("layer {name} has code that is not merged yet: {}", waiting.join(", "))));
    }
    let mut project = load_project(repo)?;
    let merged = merge(&project.model, &[Layer { name: record.name.clone(), changes: record.changes.clone() }]);
    if !merged.issues.is_empty() {
        let issues: Vec<String> = merged.issues.iter().map(ToString::to_string).collect();
        return Err(Error::Refused(format!(
            "layer {name} does not fit the model it is promoted into: {}",
            issues.join("; ")
        )));
    }
    let (nodes, edges) = counts(&project.model, &merged.model);
    if merged.model != project.model {
        project.stored = repo.write_cel(&project.stored, &project.model, &merged.model)?.model;
    }
    let marked = LayerRecord { state: LifecycleState::Merged, updated_at: repo.services().now_millis(), ..record };
    store.put(marked)?;
    send_records(repo)?;
    let folded = Summary { nodes, edges, warnings: Vec::new(), uncovered: Vec::new() };
    Ok(outcome(LayerAction::Promoted, Some(folded)))
}

pub fn delete(repo: &Repo, args: &LayerNameArgs, reporter: &Reporter) -> Result<LayerOutcome, Error> {
    fetch_records(repo, reporter)?;
    let store = repo.store().layer_store()?;
    let name = args.name.as_str();
    let action = match store.get(name)? {
        None => LayerAction::Absent,
        Some(record) if record.origin == LayerOrigin::Branch => {
            return Err(Error::Refused(format!("layer {name} mirrors a branch; delete the branch instead")));
        }
        Some(_) => match store.remove(name) {
            Ok(_) => LayerAction::Deleted,
            Err(cel_app::Error::UnknownLayer(_)) => LayerAction::Absent,
            Err(e) => return Err(e.into()),
        },
    };
    send_records(repo)?;
    Ok(LayerOutcome { layer: args.name.clone(), action, state: None, described: false, folded: None })
}

fn gc(repo: &Repo, args: &LayerGcArgs, out: &mut dyn Write) -> Result<u8, Error> {
    let remote = repo
        .store()
        .remote()
        .ok_or_else(|| cel_app::Error::NoRemote { backend: repo.store().backend().to_string() })?;
    let config = args.older_than.map_or_else(LayerGcConfig::default, |older_than| LayerGcConfig { older_than });
    let report = remote.gc_abandoned_layers(&config, args.dry_run)?;
    match args.format {
        CheckFormat::Json => print_json(out, &report)?,
        CheckFormat::Text => print_text(out, &render_gc(&report))?,
    }
    Ok(if report.failed.is_empty() { EXIT_OK } else { EXIT_FINDINGS })
}

fn render_gc(report: &LayerGcReport) -> String {
    let verb = if report.dry_run { "would delete" } else { "deleted" };
    let mut text = String::new();
    for layer in &report.removed {
        text.push_str(&format!(
            "{verb} {} ({} versions, {} spec objects)\n",
            layer.name, layer.versions, layer.objects
        ));
    }
    for (name, reason) in &report.failed {
        text.push_str(&format!("failed {name}: {reason}\n"));
    }
    for (name, reason) in &report.unreadable {
        text.push_str(&format!("skipped {name}: {reason}\n"));
    }
    if text.is_empty() {
        text.push_str("no abandoned layers to delete\n");
    }
    text
}
