//! Turns a codebase into model facts (modules, exported symbols, import edges), keeps
//! element ids stable across commits and reports drift between model anchors and code.
//! Extraction is per language: a `Registry` of `LanguageSpec`s declares each language's source files,
//! manifests and skipped directories and builds its extractor; TypeScript, Go and Rust are registered.
//! Extraction and reconciliation are pure; only `GitRenames` and `read_snapshot` touch the system.

mod config;
mod drift;
mod error;
mod extraction;
mod git;
mod go;
mod hashing;
mod hunks;
mod idmap;
mod language;
mod ownership;
mod reconcile;
mod renames;
mod resolve;
mod review;
mod rust;
mod snapshot;
mod symbol_diff;
mod treesitter;

pub use config::ReconcileConfig;
pub use drift::{Anchor, AnchoredRef, DriftStatus, RefDrift, actionable, anchor, check_drift};
pub use error::Error;
pub use extraction::{
    DuplicateSymbol, Extraction, Extractor, ImportEdge, SkipReason, SkippedPath, Snapshot, Symbol, SymbolKind,
    UnresolvedImport,
};
pub use git::{
    CancelFlag, GitConfig, ProcessConfig, ProcessOutput, SshIdentity, run_git, run_git_output, run_git_with_input,
    run_process,
};
pub use go::{GoExtractor, GoMod};
pub use hashing::HASH_SCHEME;
pub use hunks::{Hunk, LineRange, parse_hunks};
pub use idmap::{CounterIds, ElementKey, IdMap, IdSource};
pub use language::{
    ConfigWarning, Configured, Extracted, Language, LanguageSpec, ManifestName, ManifestScope, Registry,
};
pub use ownership::Ownership;
pub use reconcile::{EventKind, IdEdge, ReconcileEvent, Reconciled, reconcile};
pub use renames::{GitRenames, NameStatus, Rename, RenameSource, parse_name_status};
pub use resolve::{Resolution, ResolveConfig, UnresolvedReason};
pub use review::{Candidate, Decision, ReviewItem, ReviewKind, ReviewQueue, apply_decision};
pub use rust::RustExtractor;
pub use snapshot::{SkippedFile, SnapshotRead, normalize_source, read_snapshot};
pub use symbol_diff::{SymbolChange, SymbolChangeKind, diff_symbols};
pub use treesitter::{Located, SourceScan, TypeScriptExtractor, scan_typescript};
