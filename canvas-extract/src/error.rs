use std::io;
use std::path::PathBuf;
use std::time::Duration;

use thiserror::Error;

use crate::idmap::ElementKey;
use crate::language::Language;

/// Every way extraction, reconciliation, review and drift checks can refuse input. One enum for
/// the crate, so callers match in one place.
#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Core(#[from] canvas_core::Error),
    #[error("could not read {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("could not load a tree-sitter grammar: {0}")]
    Grammar(#[from] tree_sitter::LanguageError),
    #[error("unknown language {0:?}")]
    UnknownLanguage(String),
    #[error("language {0} is not registered")]
    LanguageNotRegistered(Language),
    #[error("language {0} is registered twice")]
    DuplicateLanguage(Language),
    #[error("module {0} is produced by two languages")]
    ModuleCollision(String),
    #[error("{path}: the parser gave up")]
    ParseAborted { path: String },
    #[error("invalid glob {pattern:?}: {reason}")]
    BadGlob { pattern: String, reason: String },
    #[error("score {0} does not fit a percentage")]
    ScoreOutOfRange(usize),
    #[error("extractions use different hash schemes ({prev} and {next}); re-extract the previous commit")]
    HashSchemeMismatch { prev: u32, next: u32 },
    #[error("review item id {0} is used by two different proposals")]
    ReviewIdCollision(String),
    #[error("invalid element key {0:?}")]
    BadElementKey(String),
    #[error("{path}: malformed tsconfig: {reason}")]
    BadTsconfig { path: String, reason: String },
    #[error("malformed go.mod: {reason}{}", value_suffix(.value))]
    BadGoMod { reason: &'static str, value: String },
    #[error("invalid config: {0}")]
    InvalidConfig(String),
    #[error("id map has no entry for {0}")]
    MissingId(ElementKey),
    #[error("id {id} is mapped to both {first} and {second}")]
    DuplicateId { id: String, first: ElementKey, second: ElementKey },
    #[error("id counter is exhausted")]
    IdExhausted,
    #[error("could not run git: {0}")]
    GitSpawn(io::Error),
    #[error("git: could not {operation}: {source}")]
    GitIo { operation: &'static str, source: io::Error },
    #[error("git did not finish within {timeout:?} and was killed{}", stderr_suffix(.stderr_tail))]
    GitTimeout { timeout: Duration, stderr_tail: String },
    #[error("git produced more than {limit} bytes of output and was killed{}", stderr_suffix(.stderr_tail))]
    GitOutputTooLarge { limit: usize, stderr_tail: String },
    #[error("git failed ({code:?}): {stderr}")]
    GitFailed { code: Option<i32>, stderr: String },
    #[error("could not run {program}: {source}")]
    ProcessSpawn { program: String, source: io::Error },
    #[error("{program}: could not {operation}: {source}")]
    ProcessIo { program: String, operation: &'static str, source: io::Error },
    #[error("{program} did not finish within {timeout:?} and was killed{}", stderr_suffix(.stderr_tail))]
    ProcessTimeout { program: String, timeout: Duration, stderr_tail: String },
    #[error("{program} produced more than {limit} bytes of output and was killed{}", stderr_suffix(.stderr_tail))]
    ProcessOutputTooLarge { program: String, limit: usize, stderr_tail: String },
    #[error("{program} was cancelled and killed")]
    Cancelled { program: String },
    #[error("could not write to the stdin of {program}: {source}")]
    StdinWrite { program: String, source: io::Error },
    #[error("unreadable git diff output: {0}")]
    BadGitOutput(String),
    #[error("revision {0:?} is unusable: it must be non-empty, contain no control characters and not start with '-'")]
    InvalidRev(String),
    #[error("no review item {0}")]
    UnknownReviewItem(String),
    #[error("review item {0} was already decided")]
    AlreadyDecided(String),
    #[error("review item {item} has no candidate {index}")]
    BadCandidate { item: String, index: usize },
    #[error("review item {item}: candidate id {id} is already used by {holder}")]
    CandidateTaken { item: String, id: String, holder: ElementKey },
    #[error("review item {item} is stale: {key} no longer holds the carried id")]
    StaleItem { item: String, key: ElementKey },
}

/// Renders the captured stderr tail of a killed process as a message suffix, or nothing when empty.
fn stderr_suffix(stderr_tail: &str) -> String {
    if stderr_tail.is_empty() { String::new() } else { format!(" (stderr: {stderr_tail})") }
}

/// Renders the offending text of a malformed manifest as a message suffix, or nothing when empty.
fn value_suffix(value: &str) -> String {
    if value.is_empty() { String::new() } else { format!(": {value:?}") }
}
