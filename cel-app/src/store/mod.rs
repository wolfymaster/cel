//! Where models and layer records are kept.

mod branch_key;
mod bucket;
mod describes;
mod discovery;
mod file_layers;
mod git_models;
mod git_remote;
mod hidden_refs;
mod in_repo;
mod layer_merge;
mod layers;
mod local_dir;
mod model_merge;
mod model_store;
pub(crate) mod plan_merge;
mod registry;
mod remote;
mod resolve;
mod services;
mod sidecar;
mod staleness;
mod sync;
mod trailers;
mod types;
mod working_state;

pub use bucket::{
    Bucket, BucketCreate, BucketEntry, BucketListing, BucketObject, BucketReplace, BucketStore, CredentialSource, ETag,
    EnvLookup, Pause, S3Location, ThreadPause,
};
pub use describes::{described_in, describes_after};
pub use discovery::{LayerBranch, LayerVerdict, layer_branches};
pub use file_layers::FileLayerStore;
pub use git_models::GitModelStore;
pub use in_repo::InRepoStore;
pub use layer_merge::Unmergeable;
pub(crate) use layers::changes_digest;
pub use layers::{
    GitLayerStore, InMemoryLayerStore, LayerListing, LayerOrigin, LayerRecord, LayerSeed, LayerStore, Pruned,
    validate_layer_name,
};
pub use local_dir::LocalDirStore;
pub use model_merge::Keep;
pub use model_store::{ModelStore, check_cel_files, check_store_place};
pub use registry::{StoreContext, StoreFactory, StoreRegistry};
pub use remote::{
    DEFAULT_ABANDONED_LAYER_TTL, DivergedReason, Fetched, GcLayer, LayerGcConfig, LayerGcReport, PushReceipt,
    RecordNote, RecordStanding, RecordsAdvance, RecordsReceipt, RemoteState, layer_of, record_label,
};
pub use resolve::{
    ChoiceFile, ConfigOrigin, ConfigText, ResolvedStore, StoreEnv, display_location, load_store_choice, resolve_store,
    set_store_choice,
};
pub use services::Services;
pub(crate) use staleness::model_freshness;
pub use staleness::{Freshness, code_relation, freshness};
pub use sync::{
    BranchConflicts, Deletion, FastForward, OpenConflict, PullOutcome, PullReport, PushOutcome, PushReport, Status,
    SyncRound, SyncState, Syncer,
};
pub(crate) use types::strip_userinfo;
pub use types::{
    BackendId, BranchName, CelFiles, ConflictChange, ConflictTarget, ContentId, Describes, ElementConflict, Expected,
    Lineage, LockId, LockInfo, LockMode, LockOperation, LockRequest, LockVersion, ModelAt, ProjectIdentity, Pulled,
    Revision, Serial, StateMeta, StoreSpec, StoredModel, WorkingState, WriteRequest,
};

#[cfg(test)]
pub(crate) mod testutil {
    use std::path::Path;

    use cel_extract::{GitConfig, run_git};

    use crate::config::{AppConfig, RepoConfig};
    use crate::repo::GitRepo;

    /// A fresh git repository on branch `main`, with no commits.
    pub(crate) fn scratch_repo() -> (tempfile::TempDir, GitRepo) {
        let dir = tempfile::tempdir().expect("temp dir");
        run_git(dir.path(), &["init", "-q", "-b", "main"], &GitConfig::default()).expect("git init");
        let repo = GitRepo::new(Path::new(dir.path()), &AppConfig::default(), &RepoConfig::default()).expect("repo");
        (dir, repo)
    }
}
