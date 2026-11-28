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
mod fsutil;
mod namespace;
mod narration;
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
pub use config::{
    AppConfig, LayerStoreKind, MAX_EVENT_CAPACITY, ModelLimits, NarrationLimits, RepoConfig, StoreConfig, WorktreeWatch,
};
pub use diagram::{ChangeStatus, Diagram, DiagramEdge, DiagramNode, RuleMark, area_of};
pub use error::Error;
pub use event::{AppChange, AppEvent};
pub use facts::{FactSource, GitFacts, NeverMerged};
pub use fsutil::{CreateOutcome, commit_files, create_new, link_new, read_capped, write_atomic};
pub use namespace::{
    CANVAS_DRAFTS_PREFIX, CANVAS_FETCH_REFSPECS, CANVAS_LAYERS_PREFIX, CANVAS_MODELS_PREFIX,
    CANVAS_REMOTE_DRAFTS_PREFIX, CANVAS_REMOTE_LAYERS_PREFIX, CANVAS_STATE_PREFIX, remote_drafts_prefix,
    remote_layers_prefix, remote_models_prefix,
};
pub use narration::{
    Anchor, Annotation, AnnotationKind, AnnotationSeverity, AnnotationStatus, AnnotationView, Description,
    DescriptionView, MergeNote, Narration, NarrationField, NarrationView, NewAnnotation,
};
pub use repo::{Branch, BranchListing, CanvasRef, CanvasRefKind, GitRepo, TreeEntry, TreeHash, TreeListing};
pub use search::{SearchField, SearchHit};
pub use source::{DirSource, GitRefSource, ModelSource, NamedSource, SourceSpec, check_unique};
pub use store::{
    BackendId, BranchName, CanvasFiles, ChoiceFile, ConfigOrigin, ConfigText, ConflictChange, ConflictTarget,
    ContentId, Deletion, Describes, DivergedReason, ElementConflict, Expected, FastForward, Fetched, FileLayerStore,
    Freshness, GitLayerStore, GitModelStore, InMemoryLayerStore, InRepoStore, LayerBranch, LayerListing, LayerOrigin,
    LayerRecord, LayerSeed, LayerStore, LayerVerdict, Lineage, LocalDirStore, LockId, LockInfo, LockMode,
    LockOperation, LockRequest, LockVersion, ModelAt, ModelStore, ProjectIdentity, Pruned, PullOutcome, PullReport,
    Pulled, PushOutcome, PushReceipt, PushReport, RecordNote, RecordStanding, RecordsAdvance, RecordsReceipt,
    RemoteState, ResolvedStore, Revision, Serial, Services, StateMeta, Status, StoreContext, StoreEnv, StoreFactory,
    StoreRegistry, StoreSpec, StoredModel, SyncState, Syncer, Unmergeable, WorkingState, WriteRequest,
    check_canvas_files, display_location, freshness, layer_branches, load_store_choice, resolve_store,
    set_store_choice, validate_layer_name,
};
pub use system::{LiveApp, OsEntropy, StoreWiring, SystemClock, live_app, live_repo_app};
pub use watcher::{
    RefreshReport, RepoWatcher, RetireReason, StoreStanding, SyncSettings, WORKING_TREE_LAYER, WorktreeMark,
};
pub use worktree::{Worktree, WorktreeCheckout, WorktreeListing};
