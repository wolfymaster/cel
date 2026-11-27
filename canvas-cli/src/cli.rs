//! Command line shape of `canvas`. Parsing only; behaviour lives in the command modules.

use std::path::PathBuf;

use crate::diff::DiffFormat;
use crate::rules::RuleSelection;
use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(name = "canvas", version, about = "Describe a repository's architecture in .canvas/")]
pub struct Cli {
    /// Any directory inside the repository to work on, keeping the model in its own .canvas/
    /// whatever canvas.toml or the user's stores.toml say.
    #[arg(long, global = true, conflicts_with_all = ["project", "store"])]
    pub repo: Option<PathBuf>,
    /// Any directory inside the project to describe (default: the current directory). Where its
    /// model is kept comes from --store, else the project's canvas.toml, else the user's
    /// stores.toml, else the project's own .canvas/.
    #[arg(long, global = true)]
    pub project: Option<PathBuf>,
    /// Keep the model in <backend>:<location>, for example local-dir:/path/to/models; the code is
    /// still read from the project. Backends: in-repo, local-dir, hidden-refs (location: empty, or
    /// the name of a remote that will share the models) and sidecar (location: the path or URL of
    /// the sidecar repository).
    // A string, parsed by `run`: clap echoes a value it rejects, and a rejected spec may hold a password.
    #[arg(long, global = true, value_name = "SPEC")]
    pub store: Option<String>,
    /// The branch whose stored model to use, instead of the checked-out branch. Needed when HEAD is
    /// detached and the model is not in the project's own .canvas/.
    #[arg(long, global = true, value_name = "BRANCH", conflicts_with = "repo")]
    pub branch: Option<String>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create .canvas/canvas.json and .canvas/guide.md from the repository's facts.
    Init,
    /// Print deterministic facts about the repository as JSON.
    Scan,
    /// Split the repository into curation units and store the plan in the git directory.
    Plan,
    /// Validate .canvas/ and resolve every code ref at HEAD.
    ///
    /// A code ref resolves when its path is a file at HEAD, or a directory holding a file; with a
    /// symbol, the symbol must be an exported symbol of an extracted language (TypeScript, Go, Rust)
    /// defined in that file, a markdown heading, or text in the file (any file under a directory). A glob path resolves when it matches a file.
    ///
    /// With --rules, the architecture rules of .canvas/rules/ (all, or the comma-separated names given) also run
    /// over the model. --json then prints {"findings": <the usual report>, "violations": [...]}.
    ///
    /// With --ci, every file under .canvas/ must also be byte-identical to what the canonical
    /// serializer writes (sorted keys, 2-space indent, trailing newline), with none missing or
    /// extra; each difference is an error naming the file (rule not-canonical). --ci works offline
    /// on the working tree and HEAD only: it never fetches or contacts a remote. With a store that
    /// keeps the model outside the checkout (hidden-refs, sidecar) a fresh CI checkout has no
    /// model yet: run `canvas pull` first (and give --branch, since CI checkouts are detached).
    ///
    /// Exit status: 0 when nothing is at error severity (warnings are allowed); 1 otherwise, and
    /// also when a `must` rule is violated (a `should` violation is only printed); 2 when the
    /// command could not run, including an unknown rule name.
    Check(CheckArgs),
    /// Print the JSON schemas of the .canvas/ format.
    Schema(SchemaArgs),
    /// Compare the model at one revision with another.
    ///
    /// Also lists the rule violations the head has and the base does not, judged by the rules in
    /// the head's .canvas/rules/. A head rule that names an engine this build lacks makes the
    /// command fail (exit 2) rather than skip the rule.
    ///
    /// --format markdown prints a report for a pull request comment: new rule violations first,
    /// then the added, modified and removed elements.
    ///
    /// Exit status: 0 whenever the comparison ran, whatever it found; 2 when it could not run.
    Diff(DiffArgs),
    /// Re-resolve code refs after the default branch moved.
    ///
    /// Compares the commit recorded in the git directory (canvas/sync.json) with HEAD and reports
    /// each code ref into an extracted language (TypeScript, Go, Rust) that drifted (body changed),
    /// moved, became ambiguous or is missing. The first run records HEAD as the baseline and rewrites nothing.
    ///
    /// With --apply, refs that moved to exactly one certain place are rewritten in .canvas/. The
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
    /// A run that changes .canvas/ is rejected. Each unit gets a few attempts, with the errors of
    /// the last one fed back; a unit that never validates writes nothing and the exit status is 1.
    Curate(CurateArgs),
    /// Import and export invariants.
    Invariants {
        #[command(subcommand)]
        command: InvariantsCommand,
    },
    /// Serve the repository's model and branch layers as a live diagram, with MCP at /mcp.
    ///
    /// Options are checked and defaulted by the server itself. SIGINT and SIGTERM stop it
    /// gracefully and exit 0.
    Serve(ServeArgs),
    /// Show or choose where the model is kept.
    Backend {
        #[command(subcommand)]
        command: BackendCommand,
    },
    /// Bring the remote's changes into this branch's model, merging when both sides changed.
    ///
    /// Only for a store with a remote (hidden-refs with a remote name, sidecar). Edits of
    /// different elements merge; when both sides changed the same element the pull keeps your
    /// version, records the conflict and exits 1, and a push stays blocked until the conflict is
    /// resolved: pull --theirs takes the remote's version of every conflicted element, or export
    /// the model, edit it and import it with --replace.
    ///
    /// Exit status: 0 when nothing is left in conflict; 1 when something is; 2 when it could not run.
    Pull(PullArgs),
    /// Publish this branch's model to the remote, when the remote has not moved since the last pull.
    ///
    /// A push that would overwrite someone else's work is refused (exit 1): run canvas pull first.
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
    /// open. The in-repo store has no model apart from the working tree: delete .canvas/ with git.
    /// Use --branch to name the branch.
    DeleteModel,
    /// Clear a lock someone holds on a branch's model, by the id status shows.
    ///
    /// A store whose updates are atomic has no locks: the command says so and exits 1.
    ForceUnlock(ForceUnlockArgs),
    /// Copy every branch's model, and the layer records, into a new local-dir store at DIR.
    ///
    /// Works from any store, so it is the way out of one: import DIR elsewhere, or keep it as a
    /// backup. DIR must not exist or must be empty.
    Export(ExportModelArgs),
    /// Copy the models and layer records of a local-dir store (as export writes it) into this store.
    ///
    /// Each branch becomes a new local version of the store's model. A branch the store already
    /// has with other content is refused (exit 1, nothing written) unless --replace; replacing
    /// also settles the branch's open conflicts, which is how an edited export resolves a pull.
    /// The in-repo store takes only the checked-out branch's model.
    Import(ImportModelArgs),
}

#[derive(Debug, Subcommand)]
pub enum BackendCommand {
    /// Show the store in use, where that choice comes from and what it can do.
    Show,
    /// Choose the store for this project.
    ///
    /// Without --committed the choice goes into the user's stores.toml, keyed by the project, and
    /// affects only this machine. With --committed it goes into the project's canvas.toml, which
    /// is committed and shared. The store's kind and location are checked; nothing is fetched.
    /// Credentials never belong in the spec.
    Set(BackendSetArgs),
}

#[derive(Debug, Args)]
pub struct BackendSetArgs {
    /// <backend>:<location>, for example sidecar:git@host:team/models.git.
    pub spec: String,
    /// Write the project's canvas.toml instead of the user's stores.toml.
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
    /// The export to read: a directory `canvas export` wrote.
    pub dir: PathBuf,
    /// Overwrite branches whose model differs, and settle their conflicts.
    #[arg(long)]
    pub replace: bool,
}

#[derive(Debug, Subcommand)]
pub enum InvariantsCommand {
    /// Extract the invariants a document states into invariant nodes.
    Import(ImportArgs),
}

#[derive(Debug, Args)]
pub struct CheckArgs {
    /// Print JSON instead of text.
    #[arg(long)]
    pub json: bool,
    /// CI mode: also require every .canvas/ file to be in canonical form. Offline: no fetch.
    #[arg(long)]
    pub ci: bool,
    /// Also run architecture rules: all of them (bare --rules), or only the comma-separated names
    /// (--rules=a,b).
    #[arg(long, num_args = 0..=1, require_equals = true, value_name = "NAMES")]
    pub rules: Option<Option<RuleSelection>>,
    /// Load more rule files from this directory, same format as .canvas/rules/. A rule name that
    /// is also in .canvas/rules/ is an error.
    #[arg(long, requires = "rules", value_name = "DIR")]
    pub rules_dir: Option<PathBuf>,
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
    /// The key `canvas_core::format_schemas` files the schema under.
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
    /// One revision (compared with the default branch) or two (base, then head).
    #[arg(required = true, num_args = 1..=2)]
    pub revisions: Vec<String>,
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
    /// Config file with the `[agent]` section; default `$XDG_CONFIG_HOME/canvas/config.toml`,
    /// else `~/.config/canvas/config.toml`.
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
    #[command(flatten)]
    pub agent: AgentArgs,
}

/// The repo-mode options of the server, passed through to its own parser.
#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Address to listen on; default 127.0.0.1:7878.
    #[arg(long, value_name = "ADDR")]
    pub bind: Option<String>,
    /// Seconds between two polls of the repository, 1 to 3600; default 2.
    #[arg(long, value_name = "SECS")]
    pub poll_interval: Option<String>,
    /// Also offer remote-tracking branches as layers.
    #[arg(long)]
    pub include_remote: bool,
    /// Also offer the uncommitted .canvas/ of the working tree as a layer.
    #[arg(long)]
    pub include_working_tree: bool,
    /// Also read every linked worktree, so a branch checked out in one shows its uncommitted .canvas/ edits live.
    #[arg(long)]
    pub include_worktrees: bool,
    /// Name of the default branch, overriding the manifest and git's own hints.
    #[arg(long, value_name = "BRANCH")]
    pub default_branch: Option<String>,
    /// Seconds between two fetches of origin, 0 to 86400; default 0, which never fetches. A store
    /// with a remote is also brought up to date then, but only where nothing local needs merging:
    /// the server never merges, records a conflict or pushes.
    #[arg(long, value_name = "SECS")]
    pub fetch_interval: Option<String>,
    /// Where layer state is kept: memory (lost on restart, the default) or store (the chosen model
    /// store's own place, not necessarily the project's repository; survives restarts). git is an
    /// alias of store.
    #[arg(long, value_name = "STORE")]
    pub layer_store: Option<String>,
}
