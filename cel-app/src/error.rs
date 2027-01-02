use std::fmt;
use std::io;
use std::time::Duration;

use cel_core::{ApplyError, LifecycleState};
use thiserror::Error;

use crate::narration::NarrationField;

/// Every way the app layer can refuse a request. One enum for the crate, so adapters map it to
/// transport errors in one place. Core refusals arrive wrapped in `Core` and `Apply`.
#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Core(#[from] cel_core::Error),
    #[error(transparent)]
    Apply(#[from] ApplyError),
    #[error(transparent)]
    Extract(#[from] cel_extract::Error),
    #[error(transparent)]
    Rules(#[from] cel_rules::Error),
    #[error("invalid layer name {name:?}: {reason}")]
    InvalidLayerName { name: String, reason: String },
    #[error("unknown layer {0}")]
    UnknownLayer(String),
    #[error("layer {0} already exists")]
    LayerExists(String),
    #[error("layer {0} listed more than once")]
    DuplicateLayer(String),
    #[error("the ref of layer {layer} moved while its version stayed the same")]
    RefMovedUnderVersion { layer: String },
    #[error("layer {name} is at version {actual}, but the write was based on version {expected}")]
    StaleVersion { name: String, expected: u64, actual: u64 },
    #[error("layer {layer} is {state}: edits are only accepted while drafting or implementing")]
    LayerNotEditable { layer: String, state: LifecycleState },
    #[error("layer {layer} is read from a branch: edits arrive by committing to the branch")]
    BranchLayerNotEditable { layer: String },
    #[error("layer {layer} is {state}, which is terminal")]
    LayerTerminal { layer: String, state: LifecycleState },
    #[error("layer {layer} has code that is not merged yet: {branches}")]
    CodeNotMerged { layer: String, branches: String },
    #[error("layer {layer} does not fit the model any more: {issues}")]
    LayerDoesNotFit { layer: String, issues: String },
    #[error("this model is not kept by the server: it changes with a commit where its files are")]
    ModelNotOwned,
    #[error(
        "layers cannot be pushed here: that takes a model kept in the project's repository, a server started with \
         --push-author, and an ssh address to push to"
    )]
    PushNotSetUp,
    #[error("the default branch has the changes of layer {layer} already")]
    NothingToPush { layer: String },
    #[error(
        "the repository has newer versions of what layer {layer} changes than were pushed, and pushing it again would \
         undo them: close the layer, and draft what is still missing in a new one"
    )]
    LayerSuperseded { layer: String },
    #[error("layer {layer} was not pushed: {reason}")]
    LayerNotPushed { layer: String, reason: String },
    #[error("branch {branch} of codebase {codebase} is not linked to the layer")]
    BranchNotLinked { codebase: String, branch: String },
    #[error("a layer takes at most {limit} branches")]
    TooManyBranches { limit: usize },
    #[error("unknown plan {0}")]
    UnknownPlan(String),
    #[error("{0} leads nowhere: name a step, plan, release or diagram element that exists")]
    UnknownReference(cel_core::Mention),
    #[error("plan {0} already exists")]
    PlanExists(String),
    #[error("plan {plan} would loop back onto itself through its child plan {child}")]
    PlanCycle { plan: String, child: String },
    #[error("plan {plan} is already the child plan of {parent}")]
    PlanHasParent { plan: String, parent: String },
    #[error("plan node {node} cannot be done while its child plan {child} is not complete")]
    ChildPlanIncomplete { node: cel_core::PlanNodeId, child: String },
    #[error("plan {plan} is the child plan of {parent}: unlink it there first")]
    PlanInUse { plan: String, parent: String },
    #[error("invalid plan: {0}")]
    InvalidPlan(#[from] cel_core::PlanError),
    #[error("unknown release {0}")]
    UnknownRelease(String),
    #[error("release {0} already exists")]
    ReleaseExists(String),
    #[error("invalid release: {0}")]
    InvalidRelease(#[from] cel_core::ReleaseError),
    #[error("release {0} has shipped: its plans can no longer be reopened, and none can join or leave it")]
    ReleaseShipped(String),
    #[error("release {release} is {status}, not ready: it ships when every plan is complete and nothing is blocked")]
    ReleaseNotReady { release: String, status: cel_core::ReleaseStatus },
    #[error("release {release} still holds the plan {plan}: move or delete its plans first")]
    ReleaseInUse { release: String, plan: String },
    #[error(
        "plan {plan} is nested under {parent}: only a top-level plan joins a release, and it brings its child plans along"
    )]
    PlanNotTopLevel { plan: String, parent: String },
    #[error("plan {plan} ships with release {release}: take it out before nesting it under another plan")]
    PlanInRelease { plan: String, release: String },
    #[error("release {release} needs {plan}, which is not one of its plans")]
    NeedNotInRelease { release: String, plan: String },
    #[error("search query must not be empty")]
    EmptyQuery,
    #[error("invalid config: {0}")]
    InvalidConfig(&'static str),
    #[error("invalid source {input:?}: {reason}")]
    InvalidSource { input: String, reason: &'static str },
    #[error("{0:?} is not NAME=SOURCE: the '=' is missing")]
    MissingSeparator(String),
    #[error("loading the base failed")]
    BaseSource(#[source] Box<Error>),
    #[error("loading layer {layer} failed")]
    LayerSource {
        layer: String,
        #[source]
        source: Box<Error>,
    },
    #[error("no .cel directory in {0}")]
    MissingCel(String),
    #[error("could not run git: {0}")]
    GitSpawn(#[source] io::Error),
    #[error("git {command} exited with {code:?}: {stderr}")]
    GitFailed { command: String, code: Option<i32>, stderr: String },
    /// Why a private key was not stored. Never quotes it.
    #[error("{0}")]
    SshKeyRefused(String),
    #[error("git {command} did not finish within {timeout:?}")]
    GitTimeout { command: String, timeout: Duration },
    #[error("{path}: {source}")]
    Io { path: String, source: io::Error },
    #[error("{0}: not valid UTF-8")]
    NotUtf8(String),
    #[error("system clock reads before the Unix epoch")]
    ClockBeforeEpoch,
    #[error("{0}: only regular files and directories are allowed under .cel, not symlinks or special files")]
    UnsupportedEntry(String),
    #[error("{path}: not a usable git repository: {reason}")]
    InvalidRepo { path: String, reason: String },
    #[error("no default branch: none of the override, the manifest, origin/HEAD, main or master exists")]
    NoDefaultBranch,
    #[error("revision {rev:?} must not be empty or start with '-'")]
    InvalidRev { rev: String },
    #[error("revision {rev:?} does not name a commit")]
    UnknownRevision { rev: String },
    #[error("path {path:?} {reason}")]
    InvalidPath { path: String, reason: &'static str },
    #[error("default branch names itself through manifests in a cycle: {0}")]
    DefaultBranchCycle(String),
    #[error("branch {0} does not exist")]
    BranchNotFound(String),
    #[error(
        "the model covers several repositories, and the {store} store keeps it inside one of them, codebase {codebase}: \
         keep it in a bucket (object-store), a directory of its own (local-dir) or a repository of its own"
    )]
    StoreInCodebase { store: String, codebase: String },
    #[error("the project lists no codebase {0:?}")]
    UnknownCodebase(String),
    #[error("the project has several codebases: name one of {}", .0.join(", "))]
    CodebaseRequired(Vec<String>),
    #[error("the code of codebase {0} is not here yet: the Projects page and list_projects show how it stands")]
    CodebaseNotCloned(String),
    #[error("folder {folder} is not in the repository on branch {branch}")]
    CodebaseFolder { folder: String, branch: String },
    #[error("this server keeps no clones: start it with --registry and --data-dir to read other repositories")]
    NoCloneDir,
    #[error("{0:?} is not a git tree hash (40 or 64 lowercase hex digits)")]
    InvalidTreeHash(String),
    #[error("git {command} printed something unexpected: {reason}")]
    GitOutput { command: String, reason: String },
    #[error("layer record {layer} uses schema {schema:?} version {version}, which this build cannot read")]
    UnsupportedRecord { layer: String, schema: String, version: u64 },
    #[error("layer record {layer} is unusable: {reason}")]
    CorruptRecord { layer: String, reason: String },
    #[error("unknown layer store {0:?}: expected \"memory\", \"store\" or its alias \"git\"")]
    UnknownLayerStore(String),
    #[error("unknown store backend {backend:?}: expected one of {known}")]
    UnknownBackend { backend: String, known: String },
    #[error("store backend {0:?} is registered twice")]
    DuplicateBackend(String),
    #[error("invalid store spec {input:?}: {reason}")]
    InvalidStoreSpec { input: String, reason: &'static str },
    #[error("a store location must not contain a password: keep credentials in the keychain or a credential helper")]
    SecretInLocation,
    #[error("store config {path}: {reason}")]
    StoreConfigFile { path: String, reason: String },
    #[error("store config {path}: the choice {spec} would not be read back for this project, so nothing was written")]
    StoreChoiceNotReadBack { path: String, spec: String },
    #[error("invalid {kind} {value:?}: {reason}")]
    InvalidStoreValue { kind: &'static str, value: String, reason: &'static str },
    #[error("invalid branch name {name:?}: {reason}")]
    InvalidBranch { name: String, reason: String },
    #[error("the model of branch {branch} changed since it was read; nothing was written")]
    StaleModel { branch: String },
    #[error("{0} already exists; the model is never overwritten")]
    ModelExists(String),
    #[error("no model is stored for branch {branch}")]
    NoStoredModel { branch: String },
    #[error(
        "the model of branch {branch} cannot be changed through this store: only the checked-out branch's working \
         tree is writable, and history is changed with git"
    )]
    ReadOnlyBranch { branch: String },
    #[error("the {backend} store cannot read {what}")]
    UnsupportedModelAt { backend: String, what: &'static str },
    #[error("HEAD is detached: there is no current branch")]
    DetachedHead,
    #[error("{0} is not a plain directory; cel will not write through it")]
    UnsafeCelDir(String),
    #[error("no user config directory: set XDG_CONFIG_HOME or HOME")]
    NoUserConfigDir,
    #[error("store {path} is unusable: {reason}")]
    StoreLayout { path: String, reason: String },
    #[error("the model has more than {limit} {what}: refusing to read it")]
    ModelTooLarge { what: &'static str, limit: u64 },
    #[error("branch {branch} is being written by someone else (lock held until {expires_ms} ms since the epoch)")]
    Locked { branch: String, expires_ms: u64 },
    #[error(
        "branch {branch} cannot be stored next to {existing}: git cannot hold the refs {branch} and {existing} at \
         once because one would be a directory inside the other"
    )]
    BranchNameClash { branch: String, existing: String },
    #[error("this store cannot delete abandoned layers from its remote")]
    LayerGcUnsupported,
    #[error("the {backend} store has no remote: there is nothing to pull from or push to")]
    NoRemote { backend: String },
    #[error(
        "the remote moved on since this model was last pulled (pulled serial {}, remote serial {}): run cel pull \
         first",
        show_serial(.pulled_serial),
        show_serial(.remote_serial)
    )]
    StalePush { pulled_serial: Option<u64>, remote_serial: Option<u64> },
    #[error("the local and the remote model of {branch} have different lineages: they never shared a history")]
    LineageMismatch { branch: String },
    #[error("branch {branch} has {count} unresolved conflict(s): resolve them before pushing")]
    UnresolvedConflicts { branch: String, count: usize },
    #[error(
        "branch {branch} is locked by {owner:?} for {operation:?} until {expires_ms} ms since the epoch: wait, or \
         clear it with force-unlock"
    )]
    RemoteLocked { branch: String, owner: String, operation: String, expires_ms: u64 },
    #[error("no lock with id {0} is held")]
    UnknownLock(String),
    #[error("the {backend} store takes no locks: its updates are atomic, so there is nothing to clear")]
    LocksAtomic { backend: String },
    #[error("the remote refused the push of {reference}: {reason}")]
    PushRejected { reference: String, reason: String },
    #[error("working state of {branch} is unusable: {reason}")]
    InvalidWorkingState { branch: String, reason: String },
    #[error("{target} is not in conflict on branch {branch} any more")]
    ConflictNotOpen { branch: String, target: String },
    #[error("the remote's model of {branch} changed since you looked at the conflict: look again")]
    ConflictMoved { branch: String },
    #[error("{target} cannot be taken from the remote: something you keep still depends on your version of it")]
    ConflictStillNeeded { target: String },
    #[error("working state of {branch} changed while it was being saved: run the command again")]
    WorkingStateChanged { branch: String },
    #[error("commit {commit} carries unusable model metadata: {reason}")]
    InvalidTrailer { commit: String, reason: String },
    #[error("{field} must not be blank")]
    EmptyNarrationText { field: NarrationField },
    #[error("{field} is {size} {unit}, over the limit of {limit}", unit = field.unit())]
    NarrationTextTooLong { field: NarrationField, size: usize, limit: usize },
    #[error("{field} holds the control character {character:?}")]
    NarrationControlChar { field: NarrationField, character: char },
    #[error("unknown {field} {value:?}")]
    UnknownNarrationWord { field: NarrationField, value: String },
    #[error("layer {layer} already has {limit} annotations")]
    TooManyAnnotations { layer: String, limit: usize },
    #[error("layer {layer} has no annotation {id}")]
    UnknownAnnotation { layer: String, id: cel_core::Id },
    #[error("annotation anchor {anchor} is in neither the base nor the branch of layer {layer}")]
    UnknownAnchor { layer: String, anchor: crate::narration::Anchor },
    #[error(
        "no credentials for {store}; tried {tried}. Set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY (and \
         AWS_SESSION_TOKEN for temporary keys), or AWS_CONTAINER_CREDENTIALS_RELATIVE_URI, or \
         AWS_WEB_IDENTITY_TOKEN_FILE with AWS_ROLE_ARN, or name a profile with AWS_PROFILE or profile=<name> in the \
         store location, or add credentials=instance to it"
    )]
    MissingCredentials { store: String, tried: String },
    #[error("{store} refused the credentials (HTTP {status}): check the access key, its permissions and the bucket")]
    StoreAuth { store: String, status: u16 },
    #[error("{store} is unavailable: {operation} did not succeed after {attempts} tries")]
    StoreUnavailable { store: String, operation: StoreOperation, attempts: u32 },
    #[error("the client runtime of {store} failed")]
    ClientRuntime {
        store: String,
        #[source]
        source: io::Error,
    },
    #[error("the environment variable {name} is set but is not valid UTF-8")]
    EnvNotUnicode { name: &'static str },
    #[error("{store} holds {key:?}, which is over the limit of {limit} bytes: refusing to read it")]
    ObjectTooLarge { store: String, key: String, limit: u64 },
    #[error("{store} refused the request (HTTP {status})")]
    StoreRefused { store: String, status: u16 },
    #[error("{store} is damaged at {key:?}: {reason}")]
    CorruptStore { store: String, key: String, reason: &'static str },
    #[error("{store} cannot encode {key:?}: {reason}")]
    StoreEncoding { store: String, key: String, reason: &'static str },
    #[error("{store} ignores conditional writes (If-None-Match, If-Match): it cannot hold a model safely")]
    ConditionsIgnored { store: String },
    #[error("layer store failed")]
    Store(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("fact source failed")]
    Facts(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// What a bucket client was doing when its retries ran out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreOperation {
    Get,
    Put,
    List,
    Remove,
    TakeLock,
    ClearLock,
}

impl fmt::Display for StoreOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Get => "get",
            Self::Put => "put",
            Self::List => "list",
            Self::Remove => "remove",
            Self::TakeLock => "take the lock",
            Self::ClearLock => "clear the lock",
        })
    }
}

fn show_serial(serial: &Option<u64>) -> String {
    serial.map_or_else(|| "none".to_owned(), |serial| serial.to_string())
}
