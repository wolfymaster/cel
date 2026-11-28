use std::io;
use std::path::PathBuf;

use thiserror::Error;

use crate::exit::{EXIT_FINDINGS, EXIT_USAGE};

/// Every way a `canvas` command can fail. One enum for the crate; `exit_code` is the single
/// place a failure turns into a process status.
#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Extract(#[from] canvas_extract::Error),
    #[error(transparent)]
    App(#[from] canvas_app::Error),
    #[error(transparent)]
    Core(#[from] canvas_core::Error),
    #[error(transparent)]
    Rules(#[from] canvas_rules::Error),
    #[error("rule {0} is defined both in the canvas and in --rules-dir")]
    DuplicateRule(canvas_core::RuleName),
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
    #[error("{0} already exists; canvas init never overwrites")]
    AlreadyExists(String),
    #[error("{0} is not valid UTF-8")]
    NotUtf8(String),
    #[error("git printed something unreadable: {0}")]
    BadGitOutput(String),
    #[error("HEAD is detached, so there is no current branch to keep the model under; pass --branch <name>")]
    DetachedHead,
    #[error("{0} has no .canvas directory; run canvas init")]
    NoCanvas(String),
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
    #[error("{0} is a symlink or not a regular file; canvas will not follow it")]
    UnsafePath(String),
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Refused(String),
    #[error("canvas server refused it: {}: {}", crate::narrate::sanitize(.code), crate::narrate::sanitize(.message))]
    ServerRefused { code: String, message: String },
    #[error(transparent)]
    ServerConfig(#[from] canvas_server::ConfigError),
    #[error(transparent)]
    Logging(#[from] canvas_server::LoggingError),
    #[error(transparent)]
    Server(#[from] canvas_server::ServerError),
    #[error("cannot reach the canvas server at {url}: {reason}")]
    ServerUnreachable { url: String, reason: String },
    #[error("canvas server: {0}")]
    ServerProtocol(String),
    #[error(
        "canvas server did not answer {tool} in time; the change may already be applied, \
         so check with `canvas annotations <layer>` before trying again"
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
        use canvas_app::Error as App;
        match self {
            Error::AlreadyExists(_) | Error::Refused(_) | Error::ServerRefused { .. } => EXIT_FINDINGS,
            Error::App(
                App::StalePush { .. }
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
