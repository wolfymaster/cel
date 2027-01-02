//! Use-case layer of cel, the layered architecture map. The HTTP/SSE server and the MCP server are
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
mod branches;
mod checkout;
mod codebases;
mod config;
mod diagram;
mod error;
mod event;
mod extract;
mod facts;
mod fsutil;
mod impact;
mod namespace;
mod narration;
mod plan_tree;
mod plans;
mod projects;
mod promote;
mod push_layer;
mod releases;
mod repo;
mod rules;
mod search;
mod source;
mod spec;
mod ssh_keys;
mod start_model;
mod store;
mod summary;
mod system;
mod watcher;
mod worktree;

pub use app::{
    AdrView, AgentPresence, App, Applied, BlockedNode, ChatInbox, ChatScope, Decisions, HeldAdr, InboxMessage,
    LayerInfo, Located, MessageContext, PlanSummary, ReleaseView, Resolved, RuleReport, Target, layer_naming_codebase,
    plan_naming_codebase,
};
pub use branches::LinkedBranch;
pub use cel_core::validate_repo_url;
pub use cel_extract::CancelFlag;
pub use checkout::{clone_project, init_project};
pub use codebases::{CloneSettings, Code, CodebaseCheckouts, CodebaseState, scopes_in};
pub use config::{
    AppConfig, AutoSync, LayerStoreKind, MAX_EVENT_CAPACITY, ModelLimits, NarrationLimits, ObjectStoreConfig,
    RepoConfig, StoreConfig, WorktreeWatch,
};
pub use diagram::{ChangeStatus, Diagram, DiagramEdge, DiagramNode, RuleMark, area_of};
pub use error::{Error, StoreOperation};
pub use event::{AppChange, AppEvent};
pub use extract::{CodeAt, extract_at};
pub use facts::{FactSource, GitFacts, NeverMerged};
pub use fsutil::{CreateOutcome, commit_files, create_new, link_new, read_capped, write_atomic};
pub use impact::{
    CodeChange, FileChange, FileStatus, ImpactOutcome, ImpactReport, ImpactRequest, NodeImpact, SymbolEdit, impact,
};
pub use namespace::{
    CEL_DRAFTS_PREFIX, CEL_FETCH_REFSPECS, CEL_LAYERS_PREFIX, CEL_MODELS_PREFIX, CEL_REMOTE_DRAFTS_PREFIX,
    CEL_REMOTE_LAYERS_PREFIX, CEL_STATE_PREFIX, remote_drafts_prefix, remote_layers_prefix, remote_models_prefix,
};
pub use narration::{
    Anchor, Annotation, AnnotationKind, AnnotationSeverity, AnnotationStatus, AnnotationView, Description,
    DescriptionView, MergeNote, Narration, NarrationField, NarrationView, NewAnnotation,
};
pub use plan_tree::{MAX_PLAN_TREE_DEPTH, PlanParent, PlanTree, PlanTreeChild};
pub use plans::{PlanDocument, PlanDocuments, PlanStore};
pub use projects::{ProjectEntry, ProjectRegistry, RegistryConflict, suggest_project_name};
pub use promote::{Promotion, StoredBase, files_with_model};
pub use push_layer::{CommitAuthor, LayerPusher, PushConfig, PushedLayer};
pub use repo::{Branch, BranchListing, CelRef, CelRefKind, GitRepo, TreeEntry, TreeHash, TreeListing};
pub use rules::RuleView;
pub use search::{SearchField, SearchHit};
pub use source::{DirSource, GitRefSource, ModelSource, NamedSource, SourceSpec, check_unique};
pub use ssh_keys::{SshKeys, StoredKey, is_access_failure, is_ssh};
pub use start_model::{Started, start_model};
pub use store::{
    BackendId, BranchConflicts, BranchName, Bucket, BucketCreate, BucketEntry, BucketListing, BucketObject,
    BucketReplace, BucketStore, CelFiles, ChoiceFile, ConfigOrigin, ConfigText, ConflictChange, ConflictTarget,
    ContentId, CredentialSource, DEFAULT_ABANDONED_LAYER_TTL, Deletion, Describes, DivergedReason, ETag,
    ElementConflict, EnvLookup, Expected, FastForward, Fetched, FileLayerStore, Freshness, GcLayer, GitLayerStore,
    GitModelStore, InMemoryLayerStore, InRepoStore, Keep, LayerBranch, LayerGcConfig, LayerGcReport, LayerListing,
    LayerOrigin, LayerRecord, LayerSeed, LayerStore, LayerVerdict, Lineage, LocalDirStore, LockId, LockInfo, LockMode,
    LockOperation, LockRequest, LockVersion, ModelAt, ModelStore, OpenConflict, Pause, ProjectIdentity, Pruned,
    PullOutcome, PullReport, Pulled, PushOutcome, PushReceipt, PushReport, RecordNote, RecordStanding, RecordsAdvance,
    RecordsReceipt, RemoteState, ResolvedStore, Revision, S3Location, Serial, Services, StateMeta, Status,
    StoreContext, StoreEnv, StoreFactory, StoreRegistry, StoreSpec, StoredModel, SyncRound, SyncState, Syncer,
    ThreadPause, Unmergeable, WorkingState, WriteRequest, check_cel_files, check_store_place, code_relation,
    described_in, describes_after, display_location, freshness, layer_branches, layer_of, load_store_choice,
    record_label, resolve_store, set_store_choice, validate_layer_name,
};
pub use summary::{CommitPair, MAX_CHANGE_SUMMARY_CHARS, MAX_SUMMARISED_CHANGES};
pub use system::{LiveApp, LiveRepo, OsEntropy, StoreWiring, SystemClock, live_app, live_repo_app};
pub use watcher::{
    ConflictDesk, OriginFetch, RefreshReport, RepoWatcher, RetireReason, StoreStanding, SyncSettings,
    WORKING_TREE_LAYER, WorktreeMark,
};
pub use worktree::{Worktree, WorktreeCheckout, WorktreeListing};
