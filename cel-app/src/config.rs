use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use crate::error::Error;
use crate::narration::{NarrationField, check_content};
use crate::push_layer::PushConfig;
use crate::ssh_keys::SshKeys;

const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_EVENT_CAPACITY: usize = 256;
/// Each queued event is held until the slowest subscriber reads it, so the capacity bounds memory.
pub const MAX_EVENT_CAPACITY: usize = 65_536;
const DEFAULT_SEARCH_LIMIT: usize = 50;
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);
const DEFAULT_READ_CACHE_ENTRIES: usize = 64;
/// Writing a model takes milliseconds; five minutes only matters to free a lock a crash left.
const DEFAULT_LOCK_TTL: Duration = Duration::from_secs(300);
/// Two writes landing during one read can prune the version it is loading; reading again settles it.
const DEFAULT_READ_ATTEMPTS: u32 = 3;
/// Taking over an expired lock takes one pass to clear it and one to create it; the third covers a
/// writer that slipped in between.
const DEFAULT_LOCK_ATTEMPTS: u32 = 3;
/// Rebased code usually moves by a handful of commits; scanning more than this costs more than a
/// stale-model warning is worth.
const DEFAULT_MAX_REBASE_SCAN: usize = 500;
/// A model is one small JSON file per element; this many files is far past any real project.
const DEFAULT_MAX_MODEL_FILES: usize = 20_000;
/// The model's files together; a real model is a few megabytes at most.
const DEFAULT_MAX_MODEL_BYTES: u64 = 64 * 1024 * 1024;
/// `.cel/nodes/x.json` is two levels under `.cel`.
const DEFAULT_MAX_MODEL_DEPTH: usize = 16;
/// Deadline for one object-store request, from sending it to its last body byte.
const DEFAULT_OBJECT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_OBJECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Tries per object-store operation, the first one included.
const DEFAULT_OBJECT_RETRY_ATTEMPTS: u32 = 4;
const DEFAULT_OBJECT_RETRY_BASE: Duration = Duration::from_millis(200);
const DEFAULT_OBJECT_RETRY_CAP: Duration = Duration::from_secs(5);
/// Largest single object (state, lock, record or model file) a read accepts: they are small JSON.
const DEFAULT_OBJECT_MAX_BYTES: u64 = 8 * 1024 * 1024;
/// Far longer than writing one small file takes, so a staging file this old was left by a crash.
const DEFAULT_OBJECT_STAGING_TTL: Duration = Duration::from_secs(3600);
/// A fetch over a slow link may take a while, but one that takes this long is stuck.
const DEFAULT_PUSH_CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// Shorter than the server's shutdown timeout, so a remote that does not answer cannot make a
/// clean stop look like a stuck one.
const DEFAULT_FINAL_PUSH_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(60);
/// Short enough that a write shows on the page well within a second, long enough that stat-ing a
/// few dozen `.cel/` directories stays a negligible load.
const DEFAULT_WORKTREE_CHECK_INTERVAL: Duration = Duration::from_millis(200);
/// `cel curate` and `cel sync` write many files within a few milliseconds; this much quiet
/// ends the burst.
const DEFAULT_WORKTREE_DEBOUNCE: Duration = Duration::from_millis(150);
const DEFAULT_TORN_READ_RETRY: Duration = Duration::from_millis(100);
/// A description is a paragraph or two; this leaves room for a page of detail.
const DEFAULT_MAX_DESCRIPTION_BYTES: usize = 16 * 1024;
/// An annotation is one finding, a few sentences.
const DEFAULT_MAX_ANNOTATION_BYTES: usize = 4 * 1024;
/// Every annotation is stored in the layer's record, so the count bounds the record's size.
const DEFAULT_MAX_ANNOTATIONS_PER_LAYER: usize = 500;
/// A name or an agent id, not a sentence.
const DEFAULT_MAX_AUTHOR_CHARS: usize = 64;
/// Narration is orthogonal to structural writes (the watcher refreshes a layer's changes while an
/// agent annotates it), so a lost race is retried rather than reported; a handful of attempts
/// outlasts a burst of refreshes without hiding a writer that never lets go.
const DEFAULT_NARRATION_WRITE_ATTEMPTS: usize = 3;
const DEFAULT_ACTIVITY_WINDOW: Duration = Duration::from_secs(4);

/// Tunables of the app layer. `Default` holds the production values; `App::new` rejects a config
/// that fails `validate`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppConfig {
    /// Deadline for each git subprocess; the process is killed when it passes.
    pub git_timeout: Duration,
    /// Events a slow subscriber may lag behind before it starts losing the oldest; at most
    /// `MAX_EVENT_CAPACITY`.
    pub event_capacity: usize,
    /// Most hits `App::search` returns.
    pub search_limit: usize,
    /// What a description or an annotation may hold.
    pub narration: NarrationLimits,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            git_timeout: DEFAULT_GIT_TIMEOUT,
            event_capacity: DEFAULT_EVENT_CAPACITY,
            search_limit: DEFAULT_SEARCH_LIMIT,
            narration: NarrationLimits::default(),
        }
    }
}

impl AppConfig {
    /// Fails when a value would make the app misbehave: a zero timeout kills every git call, a
    /// zero event capacity is refused by the channel, an enormous one is unbounded memory, a zero
    /// search limit hides every hit.
    pub fn validate(&self) -> Result<(), Error> {
        if self.git_timeout.is_zero() {
            return Err(Error::InvalidConfig("git_timeout must be greater than zero"));
        }
        if self.event_capacity == 0 {
            return Err(Error::InvalidConfig("event_capacity must be greater than zero"));
        }
        if self.event_capacity > MAX_EVENT_CAPACITY {
            return Err(Error::InvalidConfig("event_capacity must not exceed MAX_EVENT_CAPACITY"));
        }
        if self.search_limit == 0 {
            return Err(Error::InvalidConfig("search_limit must be greater than zero"));
        }
        self.narration.validate()
    }
}

/// What narration written by agents may hold, so a layer's record stays small enough to read and
/// to push however much an agent writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NarrationLimits {
    /// Longest description, in bytes of UTF-8.
    pub max_description_bytes: usize,
    /// Longest annotation text, in bytes of UTF-8.
    pub max_annotation_bytes: usize,
    /// Most annotations one layer holds, whatever their status.
    pub max_annotations_per_layer: usize,
    /// Longest author, in characters.
    pub max_author_chars: usize,
    /// Times a narration write reads, edits and stores the layer before it gives up with
    /// `StaleVersion`.
    pub write_attempts: usize,
}

impl Default for NarrationLimits {
    fn default() -> Self {
        Self {
            max_description_bytes: DEFAULT_MAX_DESCRIPTION_BYTES,
            max_annotation_bytes: DEFAULT_MAX_ANNOTATION_BYTES,
            max_annotations_per_layer: DEFAULT_MAX_ANNOTATIONS_PER_LAYER,
            max_author_chars: DEFAULT_MAX_AUTHOR_CHARS,
            write_attempts: DEFAULT_NARRATION_WRITE_ATTEMPTS,
        }
    }
}

impl NarrationLimits {
    /// Fails when a zero limit would refuse all narration.
    pub fn validate(&self) -> Result<(), Error> {
        if self.max_description_bytes == 0
            || self.max_annotation_bytes == 0
            || self.max_annotations_per_layer == 0
            || self.max_author_chars == 0
            || self.write_attempts == 0
        {
            return Err(Error::InvalidConfig("narration limits must be greater than zero"));
        }
        Ok(())
    }

    /// Fails unless `text` is a usable description: not blank, within `max_description_bytes`,
    /// with no control characters besides newline and tab.
    pub fn check_description(&self, text: &str) -> Result<(), Error> {
        check_sized(NarrationField::Description, text, text.len(), self.max_description_bytes)
    }

    /// `check_description` for an annotation, within `max_annotation_bytes`.
    pub fn check_annotation(&self, text: &str) -> Result<(), Error> {
        check_sized(NarrationField::Annotation, text, text.len(), self.max_annotation_bytes)
    }

    /// Fails unless `author` is one line of 1 to `max_author_chars` characters that is not blank
    /// and holds no control characters.
    pub fn check_author(&self, author: &str) -> Result<(), Error> {
        check_sized(NarrationField::Author, author, author.chars().count(), self.max_author_chars)
    }
}

fn check_sized(field: NarrationField, text: &str, size: usize, limit: usize) -> Result<(), Error> {
    check_content(field, text)?;
    if size > limit {
        return Err(Error::NarrationTextTooLong { field, size, limit });
    }
    Ok(())
}

/// Where repo mode keeps the layers' lifecycle state, specs and drafted changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LayerStoreKind {
    /// In process memory: gone when the process exits.
    #[default]
    Memory,
    /// The model store's own records (`ModelStore::layer_store`): hidden refs for the git-held
    /// stores, a directory for local-dir. Survives restarts. Spelled `store`; `git` is accepted as
    /// an alias.
    Store,
}

impl FromStr for LayerStoreKind {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        match input {
            "memory" => Ok(Self::Memory),
            "store" | "git" => Ok(Self::Store),
            other => Err(Error::UnknownLayerStore(other.to_owned())),
        }
    }
}

impl fmt::Display for LayerStoreKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Memory => "memory",
            Self::Store => "store",
        })
    }
}

/// What a model read accepts before it refuses the model as hostile. A model comes from places
/// others can write to (a checkout, a shared directory, a remote), so no read may be unbounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelLimits {
    /// Most files in one model.
    pub max_files: usize,
    /// Most bytes in all of a model's files together.
    pub max_bytes: u64,
    /// Most directory levels below the repository root a model file may sit at.
    pub max_depth: usize,
}

impl Default for ModelLimits {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_MAX_MODEL_FILES,
            max_bytes: DEFAULT_MAX_MODEL_BYTES,
            max_depth: DEFAULT_MAX_MODEL_DEPTH,
        }
    }
}

impl ModelLimits {
    /// Fails when a zero limit would refuse every model.
    pub fn validate(&self) -> Result<(), Error> {
        if self.max_files == 0 || self.max_bytes == 0 || self.max_depth == 0 {
            return Err(Error::InvalidConfig("model limits must be greater than zero"));
        }
        Ok(())
    }

    /// Fails with `ModelTooLarge` when `files` already breaks a limit.
    pub fn check(&self, files: &BTreeMap<String, String>) -> Result<(), Error> {
        self.check_count(files.len())?;
        let bytes = files.values().map(|text| text.len() as u64).sum::<u64>();
        if bytes > self.max_bytes {
            return Err(Error::ModelTooLarge { what: "bytes", limit: self.max_bytes });
        }
        if files.keys().any(|path| path.matches('/').count() > self.max_depth) {
            return Err(Error::ModelTooLarge { what: "directory levels", limit: self.max_depth as u64 });
        }
        Ok(())
    }

    pub(crate) fn check_count(&self, count: usize) -> Result<(), Error> {
        if count > self.max_files {
            return Err(Error::ModelTooLarge { what: "files", limit: self.max_files as u64 });
        }
        Ok(())
    }
}

/// Tunables of the object-store backend. `Default` holds the production values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectStoreConfig {
    /// Deadline set on the HTTP client for each request.
    pub request_timeout: Duration,
    /// Deadline for opening a connection.
    pub connect_timeout: Duration,
    /// Tries per operation, the first included; only 5xx answers, timeouts and connection failures
    /// are tried again.
    pub retry_attempts: u32,
    /// The pause before the second try; each later pause doubles, up to `retry_cap`.
    pub retry_base: Duration,
    /// The longest pause between two tries. Each pause is drawn uniformly from half of its length to
    /// all of it.
    pub retry_cap: Duration,
    /// Largest object a read accepts; a bigger one is refused before its body is read.
    pub max_object_bytes: u64,
    /// How old a half-written staging file in the working state's directory must be before a save
    /// removes it as left behind by a crash.
    pub staging_ttl: Duration,
}

impl Default for ObjectStoreConfig {
    fn default() -> Self {
        Self {
            request_timeout: DEFAULT_OBJECT_REQUEST_TIMEOUT,
            connect_timeout: DEFAULT_OBJECT_CONNECT_TIMEOUT,
            retry_attempts: DEFAULT_OBJECT_RETRY_ATTEMPTS,
            retry_base: DEFAULT_OBJECT_RETRY_BASE,
            retry_cap: DEFAULT_OBJECT_RETRY_CAP,
            max_object_bytes: DEFAULT_OBJECT_MAX_BYTES,
            staging_ttl: DEFAULT_OBJECT_STAGING_TTL,
        }
    }
}

impl ObjectStoreConfig {
    /// Fails when a zero deadline, attempt count or size would make every operation fail, or the
    /// cap lies below the base pause.
    pub fn validate(&self) -> Result<(), Error> {
        if self.request_timeout.is_zero() || self.connect_timeout.is_zero() {
            return Err(Error::InvalidConfig("object store timeouts must be greater than zero"));
        }
        if self.retry_attempts == 0 {
            return Err(Error::InvalidConfig("retry_attempts must be greater than zero"));
        }
        if self.retry_base.is_zero() || self.retry_cap < self.retry_base {
            return Err(Error::InvalidConfig("retry_base must be greater than zero and at most retry_cap"));
        }
        if self.max_object_bytes == 0 {
            return Err(Error::InvalidConfig("max_object_bytes must be greater than zero"));
        }
        Ok(())
    }
}

/// Tunables of the model stores. `Default` holds the production values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreConfig {
    /// How long a writer's lock on a branch holds before another writer may take it over, which
    /// is what frees a branch after a writer died holding the lock.
    pub lock_ttl: Duration,
    /// Most project commits `freshness` compares by patch id when it looks for a rebased copy of
    /// the commit a model describes; a copy further back than this is not found.
    pub max_rebase_scan: usize,
    /// How often a read that finds its version pruned starts over before it gives up.
    pub read_attempts: u32,
    /// How often a writer tries to take a branch's lock, clearing an expired one, before it gives up.
    pub lock_attempts: u32,
    /// What a read of a stored model accepts, whichever backend holds it.
    pub model_limits: ModelLimits,
    /// The object-store backend's deadlines, retries and size limit.
    pub object_store: ObjectStoreConfig,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            lock_ttl: DEFAULT_LOCK_TTL,
            max_rebase_scan: DEFAULT_MAX_REBASE_SCAN,
            read_attempts: DEFAULT_READ_ATTEMPTS,
            lock_attempts: DEFAULT_LOCK_ATTEMPTS,
            model_limits: ModelLimits::default(),
            object_store: ObjectStoreConfig::default(),
        }
    }
}

impl StoreConfig {
    /// Fails when a zero TTL would make every lock expire at once.
    pub fn validate(&self) -> Result<(), Error> {
        if self.lock_ttl.is_zero() {
            return Err(Error::InvalidConfig("lock_ttl must be greater than zero"));
        }
        if self.max_rebase_scan == 0 {
            return Err(Error::InvalidConfig("max_rebase_scan must be greater than zero"));
        }
        if self.read_attempts == 0 || self.lock_attempts == 0 {
            return Err(Error::InvalidConfig("read_attempts and lock_attempts must be greater than zero"));
        }
        self.model_limits.validate()?;
        self.object_store.validate()
    }
}

/// Tunables of repo mode: how often the repository is polled and what counts as a layer. Git
/// deadlines come from `AppConfig::git_timeout`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoConfig {
    /// Minimum time between two refreshes, as `RepoWatcher::due` measures it.
    pub poll_interval: Duration,
    /// Also consider remote-tracking branches (`origin/x`) as layers.
    pub include_remote: bool,
    /// Also expose the uncommitted `.cel/` of the working tree as a layer.
    pub include_working_tree: bool,
    /// Names the default branch, overriding the manifest and git's own hints.
    pub default_branch: Option<String>,
    /// Most `.cel/` trees kept in memory, each keyed by its tree hash; the oldest is evicted.
    pub read_cache_entries: usize,
    /// Minimum time between two fetches of `origin`, as `RepoWatcher::refresh` measures it on its
    /// injected clock; `None` never fetches. Fetching (and, for a store with a remote,
    /// fast-forwarding it) is the only network access the watcher makes unless `auto_sync` is set,
    /// and it never pushes.
    /// Each fetch prunes remote-tracking branches that vanished upstream.
    pub fetch_interval: Option<Duration>,
    /// Keep a store with a remote level with it both ways: each fetch also merges and pushes, and
    /// changes made here are sent shortly after. Needs `fetch_interval`.
    pub auto_sync: Option<AutoSync>,
    /// After each fetch, fast-forward the checked-out branch and its files to `origin`. Only for a
    /// clone nobody works in, such as one the server made: it changes the working tree.
    pub follow_origin: bool,
    /// Deadline for one fetch; the process is killed when it passes.
    pub fetch_timeout: Duration,
    /// Tried on a remote with an ssh address, before the ssh setup of the user this runs as.
    pub ssh_keys: Option<Arc<SshKeys>>,
    /// Lets a drafted layer be pushed to a new branch of the project's repository; `None` offers it
    /// nowhere. Counts only for a model kept with the code.
    pub push: Option<PushConfig>,
    /// Where layer records live; `Store` keeps them where the chosen model store keeps its own
    /// refs or files, which is not necessarily the project's repository.
    pub layer_store: LayerStoreKind,
    /// Also read every linked worktree (`git worktree add`): the layer of a branch checked out in
    /// one is that worktree's `.cel/`, uncommitted edits included.
    pub include_worktrees: bool,
    pub worktree_watch: WorktreeWatch,
}

/// How changes made here are sent when `RepoConfig::auto_sync` is on. After a failed sync the next try
/// waits `push_check_interval`, and twice as long after each further failure, up to
/// `RepoConfig::fetch_interval`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoSync {
    /// Minimum time between two looks for changes to send, so also the longest a change waits. A
    /// look reads the local store only.
    pub push_check_interval: Duration,
    /// How long shutdown waits for the last changes to be sent. What does not make it stays on disk
    /// and is sent after the next start.
    pub final_push_timeout: Duration,
}

impl Default for AutoSync {
    fn default() -> Self {
        Self { push_check_interval: DEFAULT_PUSH_CHECK_INTERVAL, final_push_timeout: DEFAULT_FINAL_PUSH_TIMEOUT }
    }
}

/// How linked worktrees are watched when `RepoConfig::include_worktrees` is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeWatch {
    /// How often each known worktree's `.cel/` is stat-ed for changes; nothing is read unless
    /// the names, sizes or modification times moved.
    pub check_interval: Duration,
    /// How long a change must stay quiet before the layers are refreshed, so a burst of writes
    /// costs one refresh.
    pub debounce: Duration,
    /// Wait before the one retry of a `.cel/` that did not load, which is usually a write
    /// caught halfway.
    pub torn_read_retry: Duration,
    /// How long a layer counts as active after its model changed.
    pub activity_window: Duration,
}

impl Default for WorktreeWatch {
    fn default() -> Self {
        Self {
            check_interval: DEFAULT_WORKTREE_CHECK_INTERVAL,
            debounce: DEFAULT_WORKTREE_DEBOUNCE,
            torn_read_retry: DEFAULT_TORN_READ_RETRY,
            activity_window: DEFAULT_ACTIVITY_WINDOW,
        }
    }
}

impl WorktreeWatch {
    /// Fails when a zero check interval would stat in a busy loop or a zero activity window would
    /// never show activity.
    pub fn validate(&self) -> Result<(), Error> {
        if self.check_interval.is_zero() {
            return Err(Error::InvalidConfig("worktree check_interval must be greater than zero"));
        }
        if self.activity_window.is_zero() {
            return Err(Error::InvalidConfig("worktree activity_window must be greater than zero"));
        }
        Ok(())
    }
}

impl Default for RepoConfig {
    fn default() -> Self {
        Self {
            poll_interval: DEFAULT_POLL_INTERVAL,
            include_remote: false,
            include_working_tree: false,
            default_branch: None,
            read_cache_entries: DEFAULT_READ_CACHE_ENTRIES,
            fetch_interval: None,
            auto_sync: None,
            follow_origin: false,
            fetch_timeout: DEFAULT_FETCH_TIMEOUT,
            push: None,
            ssh_keys: None,
            layer_store: LayerStoreKind::default(),
            include_worktrees: false,
            worktree_watch: WorktreeWatch::default(),
        }
    }
}

impl RepoConfig {
    /// Fails when a zero interval would poll or fetch in a busy loop, a zero cache could never hold
    /// the tree it just read, a zero fetch timeout kills every fetch, or the default branch
    /// override is blank or looks like a git option, or `worktree_watch` does not validate.
    pub fn validate(&self) -> Result<(), Error> {
        if self.poll_interval.is_zero() {
            return Err(Error::InvalidConfig("poll_interval must be greater than zero"));
        }
        if self.fetch_interval.is_some_and(|interval| interval.is_zero()) {
            return Err(Error::InvalidConfig("fetch_interval must be greater than zero, or None to never fetch"));
        }
        if self.auto_sync.is_some() && self.fetch_interval.is_none() {
            return Err(Error::InvalidConfig("automatic sync needs a fetch interval greater than zero"));
        }
        if self.fetch_timeout.is_zero() {
            return Err(Error::InvalidConfig("fetch_timeout must be greater than zero"));
        }
        if self.read_cache_entries == 0 {
            return Err(Error::InvalidConfig("read_cache_entries must be greater than zero"));
        }
        if let Some(name) = &self.default_branch
            && (name.trim().is_empty() || name.starts_with('-'))
        {
            return Err(Error::InvalidConfig("default_branch must not be blank or start with '-'"));
        }
        self.worktree_watch.validate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_check_text_table() {
        let limits = NarrationLimits { max_description_bytes: 8, max_annotation_bytes: 4, ..Default::default() };
        let long = "x".repeat(9);
        let cases: [(&str, bool, &str); 9] = [
            ("fine", true, "annotation at the limit"),
            ("a\nb\tc", false, "over the annotation limit by bytes"),
            ("", false, "empty"),
            (" \n\t ", false, "blank"),
            ("a\u{7}b", false, "bell"),
            ("a\rb", false, "carriage return"),
            ("a\u{0}", false, "nul"),
            ("\u{e9}\u{e9}\u{e9}", false, "six bytes of three characters"),
            (&long, false, "nine bytes"),
        ];
        for (text, annotation_ok, why) in cases {
            assert_eq!(limits.check_annotation(text).is_ok(), annotation_ok, "annotation: {why}");
        }
        assert!(limits.check_description("a\nb\tc").is_ok());
        assert!(limits.check_description("\u{e9}\u{e9}\u{e9}").is_ok());
        assert!(matches!(
            limits.check_description(&long),
            Err(Error::NarrationTextTooLong { field: NarrationField::Description, size: 9, limit: 8 })
        ));
        assert!(matches!(
            limits.check_description(" "),
            Err(Error::EmptyNarrationText { field: NarrationField::Description })
        ));
        assert!(matches!(
            limits.check_description("a\u{7}"),
            Err(Error::NarrationControlChar { character: '\u{7}', .. })
        ));
    }

    #[test]
    fn test_check_author_table() {
        let limits = NarrationLimits { max_author_chars: 4, ..Default::default() };
        let cases = [
            ("bot", true),
            ("\u{e9}\u{e9}\u{e9}\u{e9}", true),
            ("", false),
            ("   ", false),
            ("a\nb", false),
            ("a\tb", false),
            ("a\u{0}", false),
            ("abcde", false),
        ];
        for (author, ok) in cases {
            assert_eq!(limits.check_author(author).is_ok(), ok, "{author:?}");
        }
        assert!(matches!(
            limits.check_author("abcde"),
            Err(Error::NarrationTextTooLong { field: NarrationField::Author, size: 5, limit: 4 })
        ));
        assert!(matches!(limits.check_author(""), Err(Error::EmptyNarrationText { field: NarrationField::Author })));
        assert!(matches!(
            limits.check_author("a\nb"),
            Err(Error::NarrationControlChar { field: NarrationField::Author, .. })
        ));
    }

    #[test]
    fn test_narration_limits_validate_refuses_a_zero_tunable() {
        assert!(NarrationLimits::default().validate().is_ok());
        let zeroed = [
            NarrationLimits { max_description_bytes: 0, ..Default::default() },
            NarrationLimits { max_annotation_bytes: 0, ..Default::default() },
            NarrationLimits { max_annotations_per_layer: 0, ..Default::default() },
            NarrationLimits { max_author_chars: 0, ..Default::default() },
            NarrationLimits { write_attempts: 0, ..Default::default() },
        ];
        for limits in zeroed {
            assert!(matches!(limits.validate(), Err(Error::InvalidConfig(_))), "{limits:?}");
        }
    }

    #[test]
    fn test_layer_store_kind_parses_store_and_its_git_alias() {
        let table = [
            ("memory", Some(LayerStoreKind::Memory)),
            ("store", Some(LayerStoreKind::Store)),
            ("git", Some(LayerStoreKind::Store)),
            ("disk", None),
            ("", None),
            ("Store", None),
        ];
        for (text, want) in table {
            assert_eq!(text.parse::<LayerStoreKind>().ok(), want, "{text:?}");
        }
        assert_eq!(LayerStoreKind::Store.to_string(), "store");
    }

    #[test]
    fn test_store_config_defaults_validate_and_zero_ttl_fails() {
        assert!(StoreConfig::default().validate().is_ok());
        let zero = StoreConfig { lock_ttl: Duration::ZERO, ..StoreConfig::default() };
        assert!(matches!(zero.validate(), Err(Error::InvalidConfig(_))));
        let no_scan = StoreConfig { max_rebase_scan: 0, ..StoreConfig::default() };
        assert!(matches!(no_scan.validate(), Err(Error::InvalidConfig(_))));
        let no_files = StoreConfig {
            model_limits: ModelLimits { max_files: 0, ..ModelLimits::default() },
            ..StoreConfig::default()
        };
        assert!(matches!(no_files.validate(), Err(Error::InvalidConfig(_))));
    }

    #[test]
    fn test_object_store_config_rejects_each_unusable_value() {
        let good = ObjectStoreConfig::default();
        let table = [
            ObjectStoreConfig { request_timeout: Duration::ZERO, ..good },
            ObjectStoreConfig { connect_timeout: Duration::ZERO, ..good },
            ObjectStoreConfig { retry_attempts: 0, ..good },
            ObjectStoreConfig { retry_base: Duration::ZERO, ..good },
            ObjectStoreConfig { retry_cap: good.retry_base / 2, ..good },
            ObjectStoreConfig { max_object_bytes: 0, ..good },
        ];
        assert!(good.validate().is_ok());
        for config in table {
            let store = StoreConfig { object_store: config, ..StoreConfig::default() };
            assert!(matches!(store.validate(), Err(Error::InvalidConfig(_))), "{config:?}");
        }
    }

    #[test]
    fn test_model_limits_check_refuses_each_excess() {
        let limits = ModelLimits { max_files: 2, max_bytes: 4, max_depth: 2 };
        let files = |entries: &[(&str, &str)]| -> BTreeMap<String, String> {
            entries.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
        };
        assert!(limits.check(&files(&[(".cel/a", "ab"), (".cel/b", "cd")])).is_ok());
        let table = [
            (files(&[("a", ""), ("b", ""), ("c", "")]), "files"),
            (files(&[("a", "abcde")]), "bytes"),
            (files(&[("a/b/c/d", "")]), "directory levels"),
        ];
        for (input, what) in table {
            assert!(
                matches!(limits.check(&input), Err(Error::ModelTooLarge { what: got, .. }) if got == what),
                "{what}"
            );
        }
    }
}
