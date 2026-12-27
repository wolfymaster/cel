use std::io;
use std::path::PathBuf;

use thiserror::Error;

use crate::exit::{EXIT_FINDINGS, EXIT_USAGE};

/// Every way a `cel` command can fail. One enum for the crate; `exit_code` is the single
/// place a failure turns into a process status.
#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Extract(#[from] cel_extract::Error),
    #[error(transparent)]
    App(#[from] cel_app::Error),
    #[error(transparent)]
    Core(#[from] cel_core::Error),
    #[error(transparent)]
    Rules(#[from] cel_rules::Error),
    #[error("rule {0} is defined both in the cel and in --rules-dir")]
    DuplicateRule(cel_core::RuleName),
    #[error("the model pins rule pack {name} {version}, but {dir} has no pack.json")]
    PackMissing { name: cel_core::PackName, version: cel_core::PackVersion, dir: PathBuf },
    #[error("the model pins rule pack {name} {pinned}, but {dir} holds version {found}")]
    PackVersionMismatch {
        name: cel_core::PackName,
        pinned: cel_core::PackVersion,
        found: cel_core::PackVersion,
        dir: PathBuf,
    },
    #[error("{dir}/pack.json is the pack {found}, but the model pins {name} there")]
    PackNameMismatch { name: cel_core::PackName, found: cel_core::PackName, dir: PathBuf },
    #[error("pack {pack} lists rule {rule}, which has no file in {dir}")]
    PackRuleMissing { pack: cel_core::PackName, rule: cel_core::RuleName, dir: PathBuf },
    #[error("pack {pack} ships rule {rule}, which pack.json does not list")]
    PackRuleUnlisted { pack: cel_core::PackName, rule: cel_core::RuleName },
    #[error(
        "this needs a repository that is exactly one of the project's codebases, as a whole and not a folder of it"
    )]
    NotOneCodebase,
    #[error("this repository holds no code of the project: its codebases are {}", .0.join(", "))]
    NoCodebaseHere(Vec<String>),
    #[error("name the codebase with --codebase: {}", .0.join(", "))]
    WhichCodebase(Vec<String>),
    #[error("{0} is not inside a git repository")]
    NotARepo(PathBuf),
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("{path}: invalid JSON: {source}")]
    BadJson { path: String, source: serde_json::Error },
    #[error("could not write output: {0}")]
    Output(#[source] io::Error),
    #[error("could not encode output: {0}")]
    Encode(#[from] serde_json::Error),
    #[error("invalid glob {pattern:?}: {reason}")]
    BadGlob { pattern: String, reason: String },
    #[error("{0} already exists; cel init never overwrites")]
    AlreadyExists(String),
    #[error("{0} is not valid UTF-8")]
    NotUtf8(String),
    #[error("git printed something unreadable: {0}")]
    BadGitOutput(String),
    #[error("HEAD is detached, so there is no current branch to keep the model under; pass --branch <name>")]
    DetachedHead,
    #[error("{0} has no .cel directory; run cel init")]
    NoCel(String),
    #[error("sync state: {0}")]
    BadSyncState(String),
    #[error("the repository has no commits yet")]
    NoCommits,
    #[error("no schema named {0:?}")]
    UnknownSchema(String),
    #[error("invalid config: {0}")]
    InvalidConfig(String),
    #[error("agent config {path}: {reason}")]
    AgentConfig { path: String, reason: String },
    #[error("agent command exited with {code:?}: {stderr_tail}")]
    AgentFailed { code: Option<i32>, stderr_tail: String },
    #[error("agent output is not valid UTF-8")]
    AgentOutputNotUtf8,
    #[error("replay runner has no scripted answer left for prompt number {0}")]
    ReplayExhausted(usize),
    #[error("prompt template: {0}")]
    Template(String),
    #[error("{0} is a symlink or not a regular file; cel will not follow it")]
    UnsafePath(String),
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Refused(String),
    #[error("cel server refused it: {}: {}", crate::narrate::sanitize(.code), crate::narrate::sanitize(.message))]
    ServerRefused { code: String, message: String },
    #[error(transparent)]
    Server(#[from] cel_server::Error),
    #[error("cannot reach the cel server at {url}: {reason}")]
    ServerUnreachable { url: String, reason: String },
    #[error("cel server: {0}")]
    ServerProtocol(String),
    #[error(
        "cel server did not answer {tool} in time; the change may already be applied, \
         so check with `cel annotations <layer>` before trying again"
    )]
    ServerTimeout { tool: &'static str },
    #[error("cannot start the async runtime: {0}")]
    Runtime(#[source] io::Error),
}

impl Error {
    /// 1 for a command that refuses to overwrite or to sync (a stale push, open conflicts, a held
    /// lock), 2 for everything that means the command could not run. Validation findings are
    /// results of a command, not errors, and carry their own code.
    pub fn exit_code(&self) -> u8 {
        use cel_app::Error as App;
        match self {
            Error::AlreadyExists(_) | Error::Refused(_) | Error::ServerRefused { .. } => EXIT_FINDINGS,
            Error::App(
                App::UnknownPlan(_)
                | App::UnknownReference(_)
                | App::PlanExists(_)
                | App::InvalidPlan(_)
                | App::PlanCycle { .. }
                | App::PlanHasParent { .. }
                | App::ChildPlanIncomplete { .. }
                | App::PlanInUse { .. }
                | App::PlanNotTopLevel { .. }
                | App::PlanInRelease { .. }
                | App::UnknownRelease(_)
                | App::ReleaseExists(_)
                | App::InvalidRelease(_)
                | App::ReleaseShipped(_)
                | App::ReleaseNotReady { .. }
                | App::ReleaseInUse { .. }
                | App::NeedNotInRelease { .. },
            ) => EXIT_FINDINGS,
            Error::App(
                App::LayerTerminal { .. }
                | App::BranchLayerNotEditable { .. }
                | App::CodeNotMerged { .. }
                | App::LayerDoesNotFit { .. }
                | App::StalePush { .. }
                | App::UnresolvedConflicts { .. }
                | App::RemoteLocked { .. }
                | App::PushRejected { .. }
                | App::WorkingStateChanged { .. }
                | App::LineageMismatch { .. }
                | App::LocksAtomic { .. },
            ) => EXIT_FINDINGS,
            _ => EXIT_USAGE,
        }
    }
}
