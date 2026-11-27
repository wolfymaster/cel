//! Use-case layer of the layered architecture canvas. The HTTP/SSE server and the MCP server are
//! thin adapters over `App`; nothing here knows about either.
//!
//! The crate is synchronous. Layers live in a `LayerStore` as diffs against a base model that
//! mirrors main; `App` edits them under the lifecycle rules, composes them into diagrams, and
//! announces every change on a broadcast channel. Models come in through `ModelSource`
//! (`DirSource`, `GitRefSource`, parsed from a string by `SourceSpec`), or from a whole repository
//! (`GitRepo`, kept in step by `RepoWatcher`: default branch as base, other branches as read-only
//! layers). Clock and randomness are
//! injected.

mod app;
mod config;
mod diagram;
mod error;
mod event;
mod facts;
mod namespace;
mod repo;
mod search;
mod source;
mod spec;
mod store;
mod system;
mod watcher;
mod worktree;

pub use app::{App, Applied, LayerInfo, RuleReport};
pub use canvas_extract::CancelFlag;
pub use config::{AppConfig, LayerStoreKind, MAX_EVENT_CAPACITY, RepoConfig, WorktreeWatch};
pub use diagram::{ChangeStatus, Diagram, DiagramEdge, DiagramNode, RuleMark, area_of};
pub use error::Error;
pub use event::{AppChange, AppEvent};
pub use facts::{FactSource, GitFacts, NeverMerged};
pub use namespace::{
    CANVAS_DRAFTS_PREFIX, CANVAS_FETCH_REFSPECS, CANVAS_LAYERS_PREFIX, CANVAS_REMOTE_DRAFTS_PREFIX,
    CANVAS_REMOTE_LAYERS_PREFIX,
};
pub use repo::{Branch, BranchListing, CanvasRef, CanvasRefKind, GitRepo, TreeEntry, TreeHash, TreeListing};
pub use search::{SearchField, SearchHit};
pub use source::{DirSource, GitRefSource, ModelSource, NamedSource, SourceSpec, check_unique};
pub use store::{
    GitLayerStore, InMemoryLayerStore, LayerListing, LayerOrigin, LayerRecord, LayerSeed, LayerStore, Pruned,
    validate_layer_name,
};
pub use system::{LiveApp, OsEntropy, SystemClock, live_app, live_repo_app};
pub use watcher::{RefreshReport, RepoWatcher, RetireReason, WORKING_TREE_LAYER, WorktreeMark};
pub use worktree::{Worktree, WorktreeCheckout, WorktreeListing};
