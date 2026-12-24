//! Command line shape of `cel`. Parsing only; behaviour lives in the command modules.

use std::path::PathBuf;
use std::time::Duration;

use crate::diff::DiffFormat;
use crate::narrate::{TextSource, parse_server_url};
use crate::rules::RuleSelection;
use cel_app::{AnnotationKind, AnnotationSeverity, AnnotationStatus};
use cel_core::{Id, RecordedStatus, RuleName, RuleSeverity};
use cel_mcp::AnchorWire;
use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(name = "cel", version, about = "Describe a repository's architecture in .cel/")]
pub struct Cli {
    /// Any directory inside the repository to work on, keeping the model in its own .cel/
    /// whatever cel.toml or the user's stores.toml say.
    #[arg(long, global = true, conflicts_with_all = ["project", "store"])]
    pub repo: Option<PathBuf>,
    /// Any directory inside the project to describe (default: the current directory). Where its
    /// model is kept comes from --store, else the project's cel.toml, else the user's
    /// stores.toml, else the project's own .cel/.
    #[arg(long, global = true)]
    pub project: Option<PathBuf>,
    /// Keep the model in <backend>:<location>, for example local-dir:/path/to/models; the code is
    /// still read from the project. Backends: in-repo, local-dir, hidden-refs (location: empty, or
    /// the name of a remote that will share the models), sidecar (location: the path or URL of
    /// the sidecar repository) and object-store (location: s3://bucket/prefix, optionally with
    /// ?endpoint=..&region=..; credentials come from the AWS_* environment variables).
    // A string, parsed by `run`: clap echoes a value it rejects, and a rejected spec may hold a password.
    #[arg(long, global = true, value_name = "SPEC")]
    pub store: Option<String>,
    /// The branch whose stored model to use, instead of the checked-out branch. Needed when HEAD is
    /// detached and the model is not in the project's own .cel/.
    #[arg(long, global = true, value_name = "BRANCH", conflicts_with = "repo")]
    pub branch: Option<String>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create .cel/cel.json and .cel/guide.md from the repository's facts, and register the
    /// project with the cel server.
    ///
    /// The project is registered in the user's project registry (projects.toml in the config
    /// directory) under a name inferred from the manifest or the directory, so one server and one
    /// UI can host many projects: its pages live at /p/<name>/ and its MCP endpoint at
    /// /p/<name>/mcp. Running init again in an initialised repository registers it without
    /// touching the model, which is how an older project joins. A name that is already taken is
    /// asked about on a terminal; without one, pass --name or --no-register.
    ///
    /// Exit status: 0 when done; 1 when the model exists already, or the project name is taken and
    /// there is nobody to ask; 2 when it could not run.
    Init(InitArgs),
    /// List, add, remove and show the projects registered with the cel server.
    ///
    /// Exit status: 0 when done; 1 when the command was refused (a name or path already in use, an
    /// unknown project); 2 when it could not run.
    Projects {
        #[command(subcommand)]
        command: ProjectsCommand,
    },
    /// List the codebases the project is made of, and add one.
    ///
    /// Exit status: 0 when done; 2 when it could not run.
    Codebases {
        #[command(subcommand)]
        command: CodebasesCommand,
    },
    /// Print deterministic facts about the repository as JSON.
    Scan,
    /// Split the repository into curation units and store the plan in the git directory.
    Plan,
    /// List, show, create and link the plans an agent keeps while it works, without a server.
    ///
    /// Reads and writes the same plans the server shows (they live in the model
    /// store when it shares plans, else in the git directory, never in .cel/). A plan task with several steps of its own can have a child plan; a task is done
    /// only once its child plan is complete.
    ///
    /// Exit status: 0 when done; 1 when the command was refused (no such plan, a name already in
    /// use, a link that would loop or give a plan two parents, a plan still linked); 2 when it
    /// could not run.
    Plans {
        #[command(subcommand)]
        command: PlansCommand,
    },
    /// Read and edit releases: the unit of shipping that groups related plans.
    ///
    /// A release (or feature) holds the plans that must all be complete before it ships; plans of
    /// different releases are unrelated. Its status is derived from its plans: planned,
    /// in_progress, ready (every plan complete, nothing blocked) or shipped. `ship` is the person's
    /// sign-off and only works on a ready release. Releases live next to plans.
    ///
    /// Exit status: 0 when done; 1 when the command was refused (no such release, a name already
    /// in use, shipping one that is not ready, deleting one that still holds plans); 2 when it
    /// could not run.
    Releases {
        #[command(subcommand)]
        command: ReleasesCommand,
    },
    /// Validate .cel/ and resolve every code ref at HEAD.
    ///
    /// A code ref resolves when its path is a file at HEAD, or a directory holding a file; with a
    /// symbol, the symbol must be an exported symbol of an extracted language (TypeScript, Go, Rust)
    /// defined in that file, a markdown heading, or text in the file (any file under a directory). A glob path resolves when it matches a file.
    ///
    /// With --rules, the architecture rules of .cel/rules/ (all, or the comma-separated names given) also run
    /// over the model. --json then prints {"findings": <the usual report>, "violations": [...]}.
    ///
    /// With --ci, every file under .cel/ must also be byte-identical to what the canonical
    /// serializer writes (sorted keys, 2-space indent, trailing newline), with none missing or
    /// extra; each difference is an error naming the file (rule not-canonical). --ci works offline
    /// on the working tree and HEAD only: it never fetches or contacts a remote. With a store that
    /// keeps the model outside the checkout (hidden-refs, sidecar, object-store) a fresh CI checkout has no
    /// model yet: run `cel pull` first (and give --branch, since CI checkouts are detached).
    ///
    /// Exit status: 0 when nothing is at error severity (warnings are allowed); 1 otherwise, and
    /// also when a `must` rule is violated (a `should` violation is only printed); 2 when the
    /// command could not run, including an unknown rule name.
    Check(CheckArgs),
    /// Print the JSON schemas of the .cel/ format.
    Schema(SchemaArgs),
    /// Compare the model at one revision with another.
    ///
    /// Also lists the rule violations the head has and the base does not, judged by the rules in
    /// the head's .cel/rules/. A head rule that names an engine this build lacks makes the
    /// command fail (exit 2) rather than skip the rule.
    ///
    /// --format markdown prints a report for a pull request comment: new rule violations first,
    /// then the added, modified and removed elements.
    ///
    /// Exit status: 0 whenever the comparison ran, whatever it found; 2 when it could not run.
    Diff(DiffArgs),
    /// List the nodes a code change touches, and the changed files no node covers.
    ///
    /// Compares the code at one revision with another (with one revision, the default branch is
    /// the base) and looks each changed file up in the model at the head: a node owns a file when
    /// one of its code refs names the file, a directory above it or a glob matching it, whatever
    /// symbol the ref carries. A deleted file, or the old path of a renamed one, is looked up in
    /// the model at the base. Changed files inside the manifest's extract scope that no node owns
    /// are listed as unmapped.
    ///
    /// Exit status: 0 whenever the comparison ran, whatever it found; 2 when it could not run.
    Impact(ImpactArgs),
    /// Re-resolve code refs after the default branch moved.
    ///
    /// Compares the commit recorded in the git directory (cel/sync.json) with HEAD and reports
    /// each code ref into an extracted language (TypeScript, Go, Rust) that drifted (body changed),
    /// moved, became ambiguous or is missing. The first run records HEAD as the baseline and rewrites nothing.
    ///
    /// With --apply, refs that moved to exactly one certain place are rewritten in .cel/. The
    /// baseline then moves to HEAD only if nothing is left unresolved; otherwise the same report
    /// repeats on the next run until the remaining refs are fixed by hand.
    ///
    /// Exit status: 0 when no ref is missing, ambiguous or invalid; 1 when one is; 2 when the
    /// command could not run.
    Sync(SyncArgs),
    /// Describe plan units in the model with an agent; only validated results are written.
    ///
    /// The agent is the command configured in the user-level config; it runs in the repository
    /// with the user's own environment and permissions, and is expected only to print its answer.
    /// A run that changes .cel/ is rejected. Each unit gets a few attempts, with the errors of
    /// the last one fed back; a unit that never validates writes nothing and the exit status is 1.
    Curate(CurateArgs),
    /// Import the invariants a document states as invariant nodes.
    Invariants {
        #[command(subcommand)]
        command: InvariantsCommand,
    },
    /// List, show and add architecture decision records (ADRs).
    ///
    /// A record states a long-term decision about how the system works, with the reasoning,
    /// assumptions and constraints behind it and the day it was made. Records live in the model.
    /// A decision that changes gets a new record that supersedes the old one, which stays as
    /// history. A record can name a rule of .cel/rules/ that checks it.
    ///
    /// Exit status: 0 when done; 2 when it could not run (no such record or node, a title already
    /// in use).
    Adr {
        #[command(subcommand)]
        command: AdrCommand,
    },
    /// Serve the repository's model and branch layers as a live diagram, with MCP at /mcp.
    ///
    /// Options are checked and defaulted by the server itself. SIGINT and SIGTERM stop it
    /// gracefully and exit 0.
    Serve(ServeArgs),
    /// Write or replace a layer's description on a running cel server.
    ///
    /// The text comes from --text, from --file, or from standard input when neither is given
    /// (--file - also reads standard input; a terminal is not read). Exit status: 0 when written; 1
    /// when the server refused, with its code and message, including text or an author it finds
    /// invalid; 2 when the server could not be reached or did not answer in time, or the command
    /// line is wrong.
    Describe(DescribeArgs),
    /// Add an annotation to a layer on a running cel server and print its id.
    ///
    /// The anchor is the layer unless --node or --edge names an element. The text is read as for
    /// describe. Exit status as for describe.
    Annotate(AnnotateArgs),
    /// List a layer's description and annotations from a running cel server.
    ///
    /// Exit status as for describe.
    Annotations(AnnotationsArgs),
    /// Change the status of an annotation on a running cel server.
    Annotation {
        #[command(subcommand)]
        command: AnnotationCommand,
    },
    /// Create, check, abandon, delete and expire layers in the model's store, without a server.
    ///
    /// Made for CI: a pull request's layer is upserted from its description, checked against the
    /// rules, abandoned when the pull request closes, and expired later by gc. A store with a
    /// remote (object-store, sidecar, hidden-refs with a remote) is fetched first and the changes
    /// are pushed after, so the layer is shared with everyone who uses the store.
    ///
    /// Exit status: 0 when done; 1 when the command ran and found problems or was refused (rule
    /// violations, a layer that cannot be edited, a push another writer beat); 2 when it could not
    /// run (unknown layer, bad input, the store or the network failing). With --format json the
    /// result is one JSON object on standard output.
    Layer {
        #[command(subcommand)]
        command: LayerCommand,
    },
    /// Show or choose where the model is kept.
    Backend {
        #[command(subcommand)]
        command: BackendCommand,
    },
    /// Bring the remote's changes into this branch's model, merging when both sides changed.
    ///
    /// Only for a store with a remote (hidden-refs with a remote name, sidecar, object-store). Edits of
    /// different elements merge; when both sides changed the same element the pull keeps your
    /// version, records the conflict and exits 1, and a push stays blocked until the conflict is
    /// resolved: pull --theirs takes the remote's version of every conflicted element, or export
    /// the model, edit it and import it with --replace.
    ///
    /// Exit status: 0 when nothing is left in conflict; 1 when something is; 2 when it could not run.
    Pull(PullArgs),
    /// Publish this branch's model to the remote, when the remote has not moved since the last pull.
    ///
    /// A push that would overwrite someone else's work is refused (exit 1): run cel pull first.
    /// Open conflicts also block it, and are named.
    Push,
    /// Show how this branch's model stands against the remote, without touching the network.
    ///
    /// Shows whether the model is in sync, ahead, behind, diverged, local-only or remote-only (as of
    /// the last fetch; --fetch fetches first), whether it still describes the code at HEAD, the lock
    /// on it and any open conflicts. Exit status: 0 whatever it shows; 2 when it could not run.
    Status(StatusArgs),
    /// Delete this branch's model from the store.
    ///
    /// For a store with a remote, a model that was pulled or pushed is deleted here and the deletion
    /// is recorded: the next fetch does not bring it back and the next push deletes it on the remote,
    /// unless the remote's model changed meanwhile (then a pull brings that version back). A model
    /// that was never pulled or pushed is deleted here only. Refused while a pull's conflicts are
    /// open. The in-repo store has no model apart from the working tree: delete .cel/ with git.
    /// Use --branch to name the branch.
    DeleteModel,
    /// Clear a lock someone holds on a branch's model, by the id status shows.
    ///
    /// A store whose updates are atomic has no locks: the command says so and exits 1.
    ForceUnlock(ForceUnlockArgs),
    /// Copy every branch's model, the layer records, the plans and the releases into a new local-dir
    /// store at DIR.
    ///
    /// Works from any store, so it is the way out of one: import DIR elsewhere, or keep it as a
    /// backup. DIR must not exist or must be empty.
    Export(ExportModelArgs),
    /// Copy the models, layer records, plans and releases of a local-dir store (as export writes it)
    /// into this store.
    ///
    /// Each branch becomes a new local version of the store's model. A branch the store already
    /// has with other content is refused (exit 1, nothing written) unless --replace; replacing
    /// also settles the branch's open conflicts, which is how an edited export resolves a pull.
    /// A layer record, plan or release the store has with other content is refused the same way.
    /// The in-repo store takes only the checked-out branch's model.
    Import(ImportModelArgs),
}

#[derive(Debug, Subcommand)]
pub enum PlansCommand {
    /// List the top-level plans, each with the plans nested under its tasks.
    List(PlansFormatArgs),
    /// Show a plan: its tasks and their status, what can start now, refs, links and child plans.
    Show(PlansShowArgs),
    /// Show a plan with the progress of every plan nested under it.
    Tree(PlanNameArgs),
    /// Create an empty plan, optionally as the child plan of a task in another plan.
    Create(PlansCreateArgs),
    /// Make a plan the child plan of a task.
    Link(PlansLinkArgs),
    /// Take a task's child plan away (the child plan itself stays).
    Unlink(PlansUnlinkArgs),
    /// Move a top-level plan into a release, or out of any with `none`.
    Move(PlansMoveArgs),
    /// Take a decision: mark it done with the option chosen and skip the steps only the other
    /// options lead to.
    Decide(PlansDecideArgs),
    /// Wait until the person writes to the agent in a plan's chat, then print what they wrote.
    ///
    /// Run it in the background to be told of a reply without checking for one. It prints messages
    /// the agent has not confirmed reading, so one that is already there ends the wait at once. It
    /// also ends when every plan it watches is complete. It marks nothing as read.
    Wait(PlansWaitArgs),
}

#[derive(Debug, Args)]
pub struct PlansWaitArgs {
    /// The plan to watch, with the plans nested under it (default: every plan).
    pub name: Option<String>,
    /// Watch every plan of this release instead.
    #[arg(long, conflicts_with = "name")]
    pub release: Option<String>,
    /// MCP endpoint of the cel server that keeps the plans, when it runs on another machine
    /// (https://host/p/<project>/mcp). Without it, the plans of this repository are read.
    #[arg(long, value_name = "URL", value_parser = parse_server_url)]
    pub server: Option<String>,
    #[arg(long, value_enum, default_value = "text")]
    pub format: CheckFormat,
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// The project's name in the cel server's URLs, instead of the inferred one. A name that is
    /// taken by another project is an error, not a question.
    #[arg(long, value_name = "NAME", conflicts_with = "no_register")]
    pub name: Option<String>,
    /// Do not register the project with the cel server.
    #[arg(long)]
    pub no_register: bool,
}

#[derive(Debug, Subcommand)]
pub enum ProjectsCommand {
    /// List the registered projects.
    List(PlansFormatArgs),
    /// Register a repository without initialising it (default: the current one).
    Add(ProjectsAddArgs),
    /// Take a project out of the registry; its files are left alone.
    Remove(PlanNameArgs),
    /// Show a project's name, path and URLs (default: the project of the current directory).
    Show(ProjectsShowArgs),
}

#[derive(Debug, Subcommand)]
pub enum CodebasesCommand {
    /// List the codebases of the project.
    List,
    /// Add a codebase, turning a project of one repository into one of several.
    ///
    /// The first time, the project's own repository becomes a codebase too, and its name is written
    /// into every code reference, layer and plan. Everything is backed up under the git directory
    /// (cel/backups) first. Running it again changes nothing, and finishes a run that was cut short.
    ///
    /// A model whose codebases are in several repositories cannot be kept inside one of them: move
    /// it first with export, backend set and import. Stop a server that writes to the project while
    /// this runs. Layer specs have to be generated again afterwards.
    Add(CodebasesAddArgs),
}

#[derive(Debug, Args)]
pub struct CodebasesAddArgs {
    /// Its name: lowercase letters, digits and '-'.
    pub name: String,
    /// The URL its repository is cloned from.
    #[arg(long = "url", value_name = "URL")]
    pub repo_url: String,
    /// The folder of the repository that holds it, when it is not the whole repository.
    #[arg(long, value_name = "PATH")]
    pub folder: Option<String>,
    /// The branch the model describes, when it is not the repository's default.
    #[arg(long, value_name = "BRANCH")]
    pub default_branch: Option<String>,
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,
    /// What to call the project's own repository, the first time (default: the project's name).
    #[arg(long, value_name = "NAME")]
    pub current: Option<String>,
}

#[derive(Debug, Args)]
pub struct ProjectsAddArgs {
    /// A directory inside the repository; defaults to the current one.
    pub path: Option<PathBuf>,
    /// The name to register it under, instead of the inferred one.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
}

#[derive(Debug, Args)]
pub struct ProjectsShowArgs {
    /// Project name; defaults to the project of the current directory.
    pub name: Option<String>,
    #[arg(long, value_enum, default_value = "text")]
    pub format: CheckFormat,
}

#[derive(Debug, Subcommand)]
pub enum ReleasesCommand {
    /// List the releases with their status and progress, and the plans in each.
    List(PlansFormatArgs),
    /// Show a release: its status, plans, the order they must finish in, and its layer.
    Show(PlansShowArgs),
    /// Start an empty release.
    Create(ReleasesCreateArgs),
    /// Sign a ready release off as shipped.
    Ship(PlanNameArgs),
    /// Delete a release that holds no plans.
    Delete(PlanNameArgs),
    /// Order the plans of a release.
    Need {
        #[command(subcommand)]
        command: ReleaseNeedCommand,
    },
    /// Name the layer that models the whole release, or `none` to clear it.
    Layer(ReleasesLayerArgs),
}

#[derive(Debug, Subcommand)]
pub enum ReleaseNeedCommand {
    /// Make a plan finish after another.
    Add(ReleaseNeedArgs),
    /// Drop an ordering.
    Remove(ReleaseNeedArgs),
}

#[derive(Debug, Args)]
pub struct ReleasesCreateArgs {
    /// Name of the new release.
    pub name: String,
    #[arg(long)]
    pub title: String,
    /// What the release delivers.
    #[arg(long, default_value = "")]
    pub description: String,
}

#[derive(Debug, Args)]
pub struct ReleaseNeedArgs {
    /// The release.
    pub release: String,
    /// The plan that must wait.
    pub plan: String,
    /// The plan it waits for.
    pub needs: String,
}

#[derive(Debug, Args)]
pub struct ReleasesLayerArgs {
    /// The release.
    pub release: String,
    /// A layer name, or `none`.
    pub layer: String,
}

#[derive(Debug, Args)]
pub struct PlansMoveArgs {
    /// The top-level plan.
    pub name: String,
    /// The release to move it into, or `none` to take it out of its release.
    pub release: String,
}

#[derive(Debug, Args)]
pub struct PlansFormatArgs {
    #[arg(long, value_enum, default_value = "text")]
    pub format: CheckFormat,
}

#[derive(Debug, Args)]
pub struct PlanNameArgs {
    /// Plan name.
    pub name: String,
}

#[derive(Debug, Args)]
pub struct PlansShowArgs {
    /// Plan name.
    pub name: String,
    #[arg(long, value_enum, default_value = "text")]
    pub format: CheckFormat,
}

#[derive(Debug, Args)]
pub struct PlansCreateArgs {
    /// Name of the new plan.
    pub name: String,
    #[arg(long)]
    pub title: String,
    /// What the plan is for.
    #[arg(long, default_value = "")]
    pub description: String,
    /// Create the plan as the child plan of --node in this plan; nothing is created if the link
    /// is refused.
    #[arg(long, requires = "node")]
    pub parent: Option<String>,
    /// The task of --parent that the new plan belongs to.
    #[arg(long, requires = "parent")]
    pub node: Option<String>,
    /// Create the plan in this release (it ships with the release); not for a child plan.
    #[arg(long, conflicts_with = "parent")]
    pub release: Option<String>,
}

#[derive(Debug, Args)]
pub struct PlansLinkArgs {
    /// The plan holding the task.
    pub name: String,
    /// The task, by its node id.
    pub node: String,
    /// The plan to nest under the task.
    #[arg(long)]
    pub plan: String,
}

#[derive(Debug, Args)]
pub struct PlansDecideArgs {
    /// The plan holding the decision.
    pub name: String,
    /// The decision, by its node id.
    pub node: String,
    /// The option taken, by its id.
    pub option: String,
}

#[derive(Debug, Args)]
pub struct PlansUnlinkArgs {
    /// The plan holding the task.
    pub name: String,
    /// The task, by its node id.
    pub node: String,
}

#[derive(Debug, Subcommand)]
pub enum LayerCommand {
    /// Create the layer, or bring it level with a model or a list of ops.
    ///
    /// Running it again with the same input changes nothing. Without --from and --ops only the
    /// layer's existence (and description) is ensured. A layer that is merged, abandoned, under
    /// review or read from a branch cannot take new content: the command is refused, and
    /// `cel layer delete` clears the name for a reopened pull request.
    Upsert(LayerUpsertArgs),
    /// Check the model with the layer merged over it, and run the rules over the result.
    ///
    /// Same report and exit status as `cel check --layers NAME`.
    Check(LayerCheckArgs),
    /// After the pull request is merged, fold the layer's changes into the model and mark it merged.
    ///
    /// Run it from CI on the default branch: it is the statement that the pull request is merged.
    /// The layer's changes are applied to the working model and written like any other model
    /// change (push it to share it), then the layer is marked merged. Running it again changes
    /// nothing. Refused with exit 1 when the layer is abandoned, read from a branch, or its
    /// changes do not fit the model.
    Promote(LayerNameArgs),
    /// Mark the layer abandoned. An abandoned layer is expired later by `cel layer gc`.
    Abandon(LayerNameArgs),
    /// Remove the layer's record. A layer that is already gone is not an error.
    Delete(LayerNameArgs),
    /// Delete drafts abandoned longer ago than --older-than, with their stored specs, from the store's remote.
    ///
    /// Only the object-store backend can expire records; any other store fails with exit 2.
    Gc(LayerGcArgs),
}

#[derive(Debug, Args)]
pub struct LayerNameArgs {
    pub name: String,
    /// Output format: text (default) or json.
    #[arg(long, value_enum, default_value = "text")]
    pub format: CheckFormat,
}

#[derive(Debug, Args)]
pub struct LayerUpsertArgs {
    pub name: String,
    /// Make the layer's model the one in DIR/.cel/.
    #[arg(long, value_name = "DIR", conflicts_with = "ops")]
    pub from: Option<PathBuf>,
    /// Make the layer's model the base with the ops in FILE (a JSON array of ops) applied.
    #[arg(long, value_name = "FILE")]
    pub ops: Option<PathBuf>,
    /// Read the layer's description from FILE.
    #[arg(long, value_name = "PATH", conflicts_with = "description")]
    pub description_file: Option<PathBuf>,
    /// The layer's description: the text itself, or - to read it from standard input.
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,
    /// Output format: text (default) or json.
    #[arg(long, value_enum, default_value = "text")]
    pub format: CheckFormat,
}

impl LayerUpsertArgs {
    /// Where the description comes from; `None` when none was given.
    pub fn description_source(&self) -> Option<TextSource> {
        match (&self.description_file, self.description.as_deref()) {
            (Some(path), _) => Some(TextSource::File(path.clone())),
            (None, Some("-")) => Some(TextSource::Stdin),
            (None, Some(text)) => Some(TextSource::Inline(text.to_owned())),
            (None, None) => None,
        }
    }
}

#[derive(Debug, Args)]
pub struct LayerCheckArgs {
    pub name: String,
    /// Run only the comma-separated rules (--rules=a,b); by default all of them run.
    #[arg(long, num_args = 0..=1, require_equals = true, value_name = "NAMES")]
    pub rules: Option<Option<RuleSelection>>,
    /// Output format: text (default) or json.
    #[arg(long, value_enum, default_value = "text")]
    pub format: CheckFormat,
}

#[derive(Debug, Args)]
pub struct LayerGcArgs {
    /// Only drafts abandoned at least this long ago: a number and a unit, s, m, h, d or w
    /// (30m, 12h, 14d, 2w). Default: 14d.
    #[arg(long, value_name = "DURATION", value_parser = parse_age)]
    pub older_than: Option<Duration>,
    /// Report what would be deleted and delete nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Output format: text (default) or json.
    #[arg(long, value_enum, default_value = "text")]
    pub format: CheckFormat,
}

const SECONDS_PER_UNIT: [(char, u64); 5] = [('s', 1), ('m', 60), ('h', 3600), ('d', 86_400), ('w', 604_800)];

/// A span of time written as a whole number and a unit: `90s`, `30m`, `12h`, `14d`, `2w`.
pub fn parse_age(raw: &str) -> Result<Duration, String> {
    let invalid = || format!("{raw:?} is not a duration: write a whole number and a unit (s, m, h, d, w), like 14d");
    let unit = raw.chars().last().ok_or_else(invalid)?;
    let (_, seconds) = SECONDS_PER_UNIT.iter().find(|(known, _)| *known == unit).ok_or_else(invalid)?;
    let count: u64 = raw[..raw.len() - unit.len_utf8()].parse().map_err(|_| invalid())?;
    count.checked_mul(*seconds).map(Duration::from_secs).ok_or_else(invalid)
}

#[derive(Debug, Subcommand)]
pub enum BackendCommand {
    /// Show the store in use, where that choice comes from and what it can do.
    Show,
    /// Choose the store for this project.
    ///
    /// Without --committed the choice goes into the user's stores.toml, keyed by the project, and
    /// affects only this machine. With --committed it goes into the project's cel.toml, which
    /// is committed and shared. The store's kind and location are checked; nothing is fetched.
    /// Credentials never belong in the spec.
    Set(BackendSetArgs),
}

#[derive(Debug, Args)]
pub struct BackendSetArgs {
    /// <backend>:<location>, for example sidecar:git@host:team/models.git or
    /// object-store:s3://bucket/models?endpoint=https://host.
    pub spec: String,
    /// Write the project's cel.toml instead of the user's stores.toml.
    #[arg(long)]
    pub committed: bool,
}

#[derive(Debug, Args)]
pub struct PullArgs {
    /// Take the remote's version of every conflicted element instead of keeping yours.
    #[arg(long)]
    pub theirs: bool,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Print JSON instead of text.
    #[arg(long)]
    pub json: bool,
    /// Fetch from the remote first.
    #[arg(long)]
    pub fetch: bool,
}

#[derive(Debug, Args)]
pub struct ForceUnlockArgs {
    /// The lock id, as status prints it.
    pub id: String,
}

#[derive(Debug, Args)]
pub struct ExportModelArgs {
    /// Where to write the export: a directory that does not exist yet or is empty.
    pub dir: PathBuf,
}

#[derive(Debug, Args)]
pub struct ImportModelArgs {
    /// The export to read: a directory `cel export` wrote.
    pub dir: PathBuf,
    /// Overwrite models, layer records, plans and releases that differ, and settle the conflicts of
    /// the branches.
    #[arg(long)]
    pub replace: bool,
}

#[derive(Debug, Subcommand)]
pub enum AdrCommand {
    /// List the records to follow: accepted ones, and proposals still under discussion.
    List(AdrListArgs),
    /// Print a record in full, with what replaced it and what it replaced.
    Show(AdrShowArgs),
    /// Record a decision in the working branch's model.
    Add(Box<AdrAddArgs>),
}

#[derive(Debug, Args)]
pub struct AdrListArgs {
    /// Only the records that apply to this node: they govern it, something around it, or the
    /// whole system.
    #[arg(long)]
    pub node: Option<Id>,
    /// Include superseded and rejected records.
    #[arg(long)]
    pub all: bool,
    #[arg(long, value_enum, default_value = "text")]
    pub format: CheckFormat,
}

#[derive(Debug, Args)]
pub struct AdrShowArgs {
    /// The record's id.
    pub id: Id,
    #[arg(long, value_enum, default_value = "text")]
    pub format: CheckFormat,
}

#[derive(Debug, Args)]
pub struct AdrAddArgs {
    /// Short name of the decision; the id is derived from it.
    pub title: String,
    /// What was decided.
    #[arg(long)]
    pub decision: String,
    /// Why: the problem, and what made this option win.
    #[arg(long)]
    pub reasoning: String,
    /// The alternatives that were weighed, and why each lost.
    #[arg(long, default_value = "")]
    pub considerations: String,
    /// What was taken to be true.
    #[arg(long, default_value = "")]
    pub assumptions: String,
    /// Limits the decision had to respect.
    #[arg(long, default_value = "")]
    pub constraints: String,
    /// proposed, accepted or rejected.
    #[arg(long, default_value_t)]
    pub status: RecordedStatus,
    /// must or should: how strictly the decision binds.
    #[arg(long, default_value_t = RuleSeverity::Must)]
    pub severity: RuleSeverity,
    /// The rule of .cel/rules/ that checks the decision.
    #[arg(long)]
    pub rule: Option<RuleName>,
    /// Nodes the decision governs, comma-separated; leave out for the whole system.
    #[arg(long, value_delimiter = ',', value_name = "NODES")]
    pub governs: Vec<Id>,
    /// Older records this one replaces, comma-separated.
    #[arg(long, value_delimiter = ',', value_name = "ADRS")]
    pub supersedes: Vec<Id>,
    /// Records to read together with this one, comma-separated.
    #[arg(long, value_delimiter = ',', value_name = "ADRS")]
    pub relates: Vec<Id>,
}

#[derive(Debug, Subcommand)]
pub enum InvariantsCommand {
    /// Extract the invariants a document states into invariant nodes, or load an exported set.
    ///
    /// A FILE ending in .json is a set written by `invariants export`: it is applied as it is,
    /// without an agent. Add --replace to make the model's invariants exactly the file's.
    Import(ImportArgs),
    /// Print the model's invariants and their constrains edges as JSON, for editing and
    /// `invariants import --replace`.
    Export,
}

#[derive(Debug, Args)]
pub struct CheckArgs {
    /// Same as --format json.
    #[arg(long, conflicts_with = "format")]
    pub json: bool,
    /// Output format: text (default) or json.
    #[arg(long, value_enum)]
    pub format: Option<CheckFormat>,
    /// Check the model with these stored layers (comma-separated names) merged over it, and run
    /// the rules over the result; implies --rules unless given. The JSON then has `violations`
    /// (all of the merged model's) and `new_violations` (those the layers introduce).
    #[arg(long, value_delimiter = ',', value_name = "NAMES")]
    pub layers: Vec<String>,
    /// CI mode: also require every .cel/ file to be in canonical form. Offline: no fetch.
    #[arg(long)]
    pub ci: bool,
    /// Also run architecture rules: all of them (bare --rules), or only the comma-separated names
    /// (--rules=a,b).
    #[arg(long, num_args = 0..=1, require_equals = true, value_name = "NAMES")]
    pub rules: Option<Option<RuleSelection>>,
    /// Load more rule files from this directory, same format as .cel/rules/. A rule name that
    /// is also in .cel/rules/ is an error.
    #[arg(long, requires = "rules", value_name = "DIR")]
    pub rules_dir: Option<PathBuf>,
    /// Where the rule packs pinned in cel.json live, one directory per pack. Defaults to
    /// rule-packs/ in the repository.
    #[arg(long, requires = "rules", value_name = "DIR")]
    pub packs_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CheckFormat {
    Text,
    Json,
}

impl CheckArgs {
    /// True when the output is JSON, by --format or its --json alias.
    pub fn wants_json(&self) -> bool {
        self.json || self.format == Some(CheckFormat::Json)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SchemaKind {
    Manifest,
    Node,
    Edge,
    Machine,
    Ops,
    Rule,
}

impl SchemaKind {
    /// The key `cel_core::format_schemas` files the schema under.
    pub fn key(self) -> &'static str {
        match self {
            SchemaKind::Manifest => "manifest",
            SchemaKind::Node => "node",
            SchemaKind::Edge => "edge",
            SchemaKind::Machine => "machine",
            SchemaKind::Ops => "ops",
            SchemaKind::Rule => "rule",
        }
    }
}

#[derive(Debug, Args)]
pub struct SchemaArgs {
    /// Print only this schema.
    #[arg(long, value_enum)]
    pub kind: Option<SchemaKind>,
}

#[derive(Debug, Args)]
pub struct DiffArgs {
    /// One revision (compared with the default branch) or two (base, then head). With --layer,
    /// zero or one: the base, which defaults to the default branch.
    #[arg(required_unless_present = "layer", num_args = 0..=2)]
    pub revisions: Vec<String>,
    /// Compare the base with the model after this stored layer is merged over it, instead of
    /// with a head revision.
    #[arg(long, value_name = "NAME")]
    pub layer: Option<String>,
    /// Same as --format json; kept so existing scripts keep working.
    #[arg(long, hide = true, conflicts_with = "format")]
    json: bool,
    /// Output format: text (default), json or markdown.
    #[arg(long, value_name = "FORMAT")]
    format: Option<DiffFormat>,
}

impl DiffArgs {
    /// The chosen format, with the `--json` alias folded in.
    pub fn format(&self) -> DiffFormat {
        match (self.format, self.json) {
            (Some(format), _) => format,
            (None, true) => DiffFormat::Json,
            (None, false) => DiffFormat::Text,
        }
    }
}

#[derive(Debug, Args)]
pub struct ImpactArgs {
    /// One revision (compared with the default branch) or two (base, then head).
    #[arg(required = true, num_args = 1..=2)]
    pub revisions: Vec<String>,
    /// The codebase to compare, when this repository holds several of the project's.
    #[arg(long, value_name = "NAME")]
    pub codebase: Option<String>,
    /// Print JSON instead of text.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct SyncArgs {
    /// Rewrite refs that moved to exactly one certain place, then record HEAD as synced.
    #[arg(long)]
    pub apply: bool,
    /// Print JSON instead of text.
    #[arg(long)]
    pub json: bool,
}

/// Where the agent command comes from.
#[derive(Debug, Args)]
pub struct AgentArgs {
    /// Config file with the `[agent]` section; default `$XDG_CONFIG_HOME/cel/config.toml`,
    /// else `~/.config/cel/config.toml`.
    #[arg(long)]
    pub agent_config: Option<PathBuf>,
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("selection").required(true).args(["unit", "all"])))]
pub struct CurateArgs {
    /// A unit id (component:web) or id prefix (web) from the plan.
    pub unit: Option<String>,
    /// Curate every unit of the plan.
    #[arg(long)]
    pub all: bool,
    /// The unit is already in the model: revise it and keep its ids.
    #[arg(long)]
    pub update: bool,
    /// Print the summary and ops without writing.
    #[arg(long)]
    pub dry_run: bool,
    /// Print JSON instead of text.
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub agent: AgentArgs,
}

#[derive(Debug, Args)]
pub struct ImportArgs {
    /// A document in the repository (CLAUDE.md, AGENTS.md, CONTRIBUTING.md, ...).
    pub file: PathBuf,
    /// Print the summary and ops without writing.
    #[arg(long)]
    pub dry_run: bool,
    /// Print JSON instead of text.
    #[arg(long)]
    pub json: bool,
    /// For a .json file: drop the invariants the file does not hold, and replace those it does,
    /// all in one write.
    #[arg(long)]
    pub replace: bool,
    #[command(flatten)]
    pub agent: AgentArgs,
}

/// The repo-mode options of the server, passed through to its own parser.
#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Serve every project in the registry (see `cel projects list`) instead of this repository.
    /// Projects added later by `cel init` join while the server runs.
    #[arg(long, conflicts_with_all = ["include_remote", "include_working_tree", "include_worktrees", "default_branch", "fetch_interval", "sync", "layer_store"])]
    pub all: bool,
    /// Address to listen on; default 127.0.0.1:7878.
    #[arg(long, value_name = "ADDR")]
    pub bind: Option<String>,
    /// Seconds between two polls of the repository, 1 to 3600; default 2.
    #[arg(long, value_name = "SECS")]
    pub poll_interval: Option<String>,
    /// Also offer remote-tracking branches as layers.
    #[arg(long)]
    pub include_remote: bool,
    /// Also offer the uncommitted .cel/ of the working tree as a layer.
    #[arg(long)]
    pub include_working_tree: bool,
    /// Also read every linked worktree, so a branch checked out in one shows its uncommitted .cel/ edits live.
    #[arg(long)]
    pub include_worktrees: bool,
    /// Name of the default branch, overriding the manifest and git's own hints.
    #[arg(long, value_name = "BRANCH")]
    pub default_branch: Option<String>,
    /// Seconds between two fetches of origin, 0 to 86400; default 0, which never fetches. A store
    /// with a remote is also brought up to date then, but only where nothing local needs merging:
    /// without --sync the server never merges, records a conflict or pushes.
    #[arg(long, value_name = "SECS")]
    pub fetch_interval: Option<String>,
    /// Keep the store and its remote level both ways: merge on every fetch (every 60 seconds unless
    /// --fetch-interval says otherwise) and send changes made here within seconds and on shutdown. A
    /// conflict keeps the version here and holds that branch back until it is resolved. Layer
    /// state is kept in the store unless --layer-store says otherwise.
    #[arg(long)]
    pub sync: bool,
    /// Where layer state is kept: memory (lost on restart, the default) or store (the chosen model
    /// store's own place, not necessarily the project's repository; survives restarts). git is an
    /// alias of store.
    #[arg(long, value_name = "STORE")]
    pub layer_store: Option<String>,
}

#[derive(Debug, Args)]
pub struct ServerArgs {
    /// MCP endpoint of the cel server to talk to (http or https). Defaults to the MCP endpoint of
    /// this repository's project when it is registered (/p/<name>/mcp), else to the single-project
    /// endpoint at 127.0.0.1:7878.
    #[arg(long, value_name = "URL", value_parser = parse_server_url)]
    pub server: Option<String>,
}

#[derive(Debug, Args)]
pub struct TextArgs {
    /// The text itself.
    #[arg(long, conflicts_with = "file")]
    pub text: Option<String>,
    /// Read the text from this file; `-` reads standard input.
    #[arg(long, value_name = "PATH")]
    pub file: Option<PathBuf>,
}

impl TextArgs {
    /// `--text`, else `--file`, else standard input; `--file -` is standard input too.
    pub fn source(&self) -> TextSource {
        match (&self.text, &self.file) {
            (Some(text), _) => TextSource::Inline(text.clone()),
            (None, Some(path)) if path.as_os_str() != "-" => TextSource::File(path.clone()),
            (None, _) => TextSource::Stdin,
        }
    }
}

fn parse_word<T: std::str::FromStr<Err = cel_app::Error>>(raw: &str) -> Result<T, String> {
    raw.parse().map_err(|e: cel_app::Error| e.to_string())
}

#[derive(Debug, Args)]
pub struct DescribeArgs {
    /// Layer to describe, e.g. feat/billing.
    pub layer: String,
    #[command(flatten)]
    pub text: TextArgs,
    /// Who is writing; defaults to this client's name.
    #[arg(long)]
    pub author: Option<String>,
    #[command(flatten)]
    pub server: ServerArgs,
}

#[derive(Debug, Args)]
pub struct AnnotateArgs {
    /// Layer to annotate.
    pub layer: String,
    /// One of gap, risk, question, decision, note.
    #[arg(long, value_parser = parse_word::<AnnotationKind>)]
    pub kind: AnnotationKind,
    /// One of must, should, info.
    #[arg(long, value_parser = parse_word::<AnnotationSeverity>)]
    pub severity: AnnotationSeverity,
    /// Anchor on this node instead of the layer.
    #[arg(long, value_name = "ID", conflicts_with = "edge")]
    pub node: Option<String>,
    /// Anchor on this edge instead of the layer.
    #[arg(long, value_name = "ID")]
    pub edge: Option<String>,
    #[command(flatten)]
    pub text: TextArgs,
    /// Who is writing; defaults to this client's name.
    #[arg(long)]
    pub author: Option<String>,
    #[command(flatten)]
    pub server: ServerArgs,
}

impl AnnotateArgs {
    pub fn anchor(&self) -> AnchorWire {
        match (&self.node, &self.edge) {
            (Some(id), _) => AnchorWire::Node { id: id.clone() },
            (None, Some(id)) => AnchorWire::Edge { id: id.clone() },
            (None, None) => AnchorWire::Layer,
        }
    }
}

/// A narration command, borrowed from the `Command` it was parsed into.
#[derive(Clone, Copy, Debug)]
pub enum NarrationCommand<'a> {
    Describe(&'a DescribeArgs),
    Annotate(&'a AnnotateArgs),
    Annotations(&'a AnnotationsArgs),
    Annotation(&'a AnnotationCommand),
}

impl Command {
    /// The command as a narration command, or `None` for any other. The narration commands talk
    /// to a running server and never open the repository, so callers answer them first.
    pub fn narration(&self) -> Option<NarrationCommand<'_>> {
        match self {
            Self::Describe(args) => Some(NarrationCommand::Describe(args)),
            Self::Annotate(args) => Some(NarrationCommand::Annotate(args)),
            Self::Annotations(args) => Some(NarrationCommand::Annotations(args)),
            Self::Annotation { command } => Some(NarrationCommand::Annotation(command)),
            _ => None,
        }
    }
}

/// Which annotations `cel annotations` lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusFilter {
    All,
    Only(AnnotationStatus),
}

impl StatusFilter {
    /// The status to ask the server for; none means every status.
    pub fn filter(self) -> Option<AnnotationStatus> {
        match self {
            Self::All => None,
            Self::Only(status) => Some(status),
        }
    }
}

fn parse_filter(raw: &str) -> Result<StatusFilter, String> {
    match raw {
        "all" => Ok(StatusFilter::All),
        other => parse_word::<AnnotationStatus>(other)
            .map(StatusFilter::Only)
            .map_err(|_| format!("unknown status {other:?}: expected open, resolved, dismissed or all")),
    }
}

#[derive(Debug, Args)]
pub struct AnnotationsArgs {
    /// Layer to read.
    pub layer: String,
    /// open, resolved, dismissed or all.
    #[arg(long, default_value = "open", value_parser = parse_filter)]
    pub status: StatusFilter,
    /// Print the server's JSON instead of a table.
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub server: ServerArgs,
}

#[derive(Debug, Subcommand)]
pub enum AnnotationCommand {
    /// Mark an annotation as dealt with.
    Resolve(AnnotationTarget),
    /// Mark an annotation as not worth acting on.
    Dismiss(AnnotationTarget),
    /// Open a resolved or dismissed annotation again.
    Reopen(AnnotationTarget),
}

impl AnnotationCommand {
    /// The annotation addressed and the status it gets.
    pub fn target(&self) -> (&AnnotationTarget, AnnotationStatus) {
        match self {
            Self::Resolve(target) => (target, AnnotationStatus::Resolved),
            Self::Dismiss(target) => (target, AnnotationStatus::Dismissed),
            Self::Reopen(target) => (target, AnnotationStatus::Open),
        }
    }
}

#[derive(Debug, Args)]
pub struct AnnotationTarget {
    /// Layer holding the annotation.
    pub layer: String,
    /// Id of the annotation, as annotate printed it.
    pub id: String,
    /// Who is changing the status; defaults to this client's name.
    #[arg(long)]
    pub author: Option<String>,
    #[command(flatten)]
    pub server: ServerArgs,
}
