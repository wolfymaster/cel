use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use cel_core::{Manifest, Model, RuleDef, RuleName, Warning, deserialize_cel};
use cel_extract::{CancelFlag, GitConfig, run_git, run_git_output, run_git_with_input};

use crate::config::{AppConfig, ModelLimits, RepoConfig};
use crate::error::Error;
use crate::namespace::{CEL_DRAFTS_PREFIX, CEL_LAYERS_PREFIX, remote_drafts_prefix, remote_layers_prefix};
use crate::source::{git_error, read_cel_dir};
use crate::ssh_keys::SshKeys;
use crate::store::strip_userinfo;

/// Directory holding the model inside a tree; must match the prefix `cel_core::serialize`
/// writes.
const CEL_DIR: &str = ".cel";
const CEL_DIR_PREFIX: &str = ".cel/";
const LOCAL_BRANCH_PREFIX: &str = "refs/heads/";
const REMOTE_BRANCH_PREFIX: &str = "refs/remotes/";
/// Prefix of the layer name of a remote-tracking branch whose plain name a local branch holds.
pub(crate) const REMOTE_LAYER_NAME_PREFIX: &str = "remotes/";
const ORIGIN_HEAD_REF: &str = "refs/remotes/origin/HEAD";
const ORIGIN_BRANCH_PREFIX: &str = "refs/remotes/origin/";
/// Tried in order when nothing names the default branch explicitly.
const CONVENTIONAL_DEFAULTS: [&str; 2] = ["main", "master"];
/// File modes git gives a regular file; anything else (symlink, submodule) is refused.
const REGULAR_FILE_MODES: [&str; 2] = ["100644", "100755"];
const SHA1_HEX_LEN: usize = 40;
const SHA256_HEX_LEN: usize = 64;
/// `git ... --quiet` commands that find nothing exit with this code instead of failing.
/// The repository setting that marks a directory as a sidecar working copy cel made.
pub(crate) const SIDECAR_MARKER_KEY: &str = "cel.sidecar";
const NOT_FOUND_EXIT_CODE: i32 = 1;
/// Author and committer of every commit the layer store writes; fixed so records never depend on
/// the user's git configuration.
const STORE_IDENT: &str = "cel <cel@localhost>";
const REMOTE_NAME: &str = "origin";
const GIT_PROGRAM: &str = "git";
/// Every transport a cel fetch or push may use. git's other transports run programs
/// (`ext::`) or are not network protocols; a user's own configuration must not enable them either.
pub(crate) const PROTOCOL_PINS: [&str; 14] = [
    "-c",
    "protocol.allow=never",
    "-c",
    "protocol.ext.allow=never",
    "-c",
    "protocol.https.allow=always",
    "-c",
    "protocol.ssh.allow=always",
    "-c",
    "protocol.file.allow=always",
    "-c",
    "protocol.git.allow=always",
    "-c",
    "protocol.http.allow=never",
];
/// `git push` exits with this code when the remote refused a ref; any other failure is fatal.
const PUSH_REFUSED_EXIT_CODE: i32 = 1;
/// A refused push is explained by at most this many of git's lines.
const MAX_REFUSAL_LINES: usize = 5;

/// The hash of a git tree object: 40 (SHA-1) or 64 (SHA-256) lowercase hex digits. Two commits
/// with the same `.cel/` tree hash hold byte-identical model files.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TreeHash(String);

impl TreeHash {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for TreeHash {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        let right_length = matches!(input.len(), SHA1_HEX_LEN | SHA256_HEX_LEN);
        if right_length && input.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            Ok(Self(input.to_owned()))
        } else {
            Err(Error::InvalidTreeHash(input.to_owned()))
        }
    }
}

impl fmt::Display for TreeHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A branch and the commit it points at. Remote-tracking branches are named `origin/x`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branch {
    pub name: String,
    pub commit: String,
    /// A remote-tracking branch (`refs/remotes/...`) rather than a local one. A remote-tracking
    /// name can equal a local branch's (a local branch literally called `origin/x`).
    pub is_remote: bool,
}

/// What `GitRepo::branches` found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BranchListing {
    /// Local branches first, then remote-tracking ones, each group ordered by ref name.
    pub branches: Vec<Branch>,
    /// Ref names that are not valid UTF-8 and so cannot be branches here, lossily decoded.
    pub unreadable: Vec<String>,
}

/// Which namespace a hidden cel ref lives in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CelRefKind {
    /// A record of a layer that has a branch (`refs/cel/layers/<branch>`).
    Layer,
    /// A record of a layer without a branch (`refs/cel/drafts/<name>`).
    Draft,
}

impl CelRefKind {
    /// The full ref name of the record of layer `name` in this namespace: the local one, or the
    /// copy fetched from `remote`.
    pub(crate) fn ref_name(self, remote: Option<&str>, name: &str) -> String {
        let prefix = match (self, remote) {
            (Self::Layer, None) => CEL_LAYERS_PREFIX.to_owned(),
            (Self::Draft, None) => CEL_DRAFTS_PREFIX.to_owned(),
            (Self::Layer, Some(remote)) => remote_layers_prefix(remote),
            (Self::Draft, Some(remote)) => remote_drafts_prefix(remote),
        };
        format!("{prefix}{name}")
    }
}

/// A hidden cel ref: the layer record commit one layer name points at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CelRef {
    /// The layer name: the ref name without its namespace prefix.
    pub name: String,
    pub kind: CelRefKind,
    /// A fetched copy of the remote's ref rather than a local one.
    pub fetched: bool,
    pub commit: String,
}

/// What a compare-and-swap of one ref did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefSwap {
    Done,
    /// The ref did not hold the expected value; nothing changed.
    Conflict,
}

/// One edit of a `GitRepo::transact` transaction, with the value its ref must hold for the
/// transaction to go through.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RefEdit<'a> {
    /// Points the ref at `new`; it must hold `expected` (`None`: not exist).
    Set { refname: &'a str, new: &'a str, expected: Option<&'a str> },
    /// Deletes the ref; it must hold `expected`.
    Delete { refname: &'a str, expected: &'a str },
    /// Changes nothing; the ref must not exist.
    Absent { refname: &'a str },
}

impl RefEdit<'_> {
    fn refname(&self) -> &str {
        match self {
            Self::Set { refname, .. } | Self::Delete { refname, .. } | Self::Absent { refname } => refname,
        }
    }

    fn id_len(&self) -> Option<usize> {
        match self {
            Self::Set { new, .. } => Some(new.len()),
            Self::Delete { expected, .. } => Some(expected.len()),
            Self::Absent { .. } => None,
        }
    }

    fn expected(&self) -> Option<&str> {
        match self {
            Self::Set { expected, .. } => *expected,
            Self::Delete { expected, .. } => Some(expected),
            Self::Absent { .. } => None,
        }
    }
}

/// What kind of object a tree entry names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TreeKind {
    Blob,
    Tree,
}

/// The files of an already stored model with their blob ids, so writing a changed model hashes
/// only the files that changed.
#[derive(Default)]
pub(crate) struct ReusableBlobs {
    texts: CelFiles,
    oids: BTreeMap<String, String>,
}

impl ReusableBlobs {
    fn blob_of(&self, path: &str, text: &str) -> Option<&str> {
        (self.texts.get(path).map(String::as_str) == Some(text)).then(|| self.oids.get(path).map(String::as_str))?
    }
}

/// A directory of the tree being written: its blobs and subdirectories by name.
#[derive(Default)]
struct DirNode {
    dirs: BTreeMap<String, DirNode>,
    blobs: BTreeMap<String, String>,
}

impl DirNode {
    /// Fails with `InvalidPath` when a name would be both a file and a directory, which `mktree`
    /// accepts and writes as a corrupt tree.
    fn insert(&mut self, path: &str, blob: String) -> Result<(), Error> {
        let clash = |name: &str| Error::InvalidPath { path: name.to_owned(), reason: "is both a file and a directory" };
        match path.split_once('/') {
            Some((dir, rest)) => {
                if self.blobs.contains_key(dir) {
                    return Err(clash(dir));
                }
                self.dirs.entry(dir.to_owned()).or_default().insert(rest, blob)
            }
            None => {
                if self.dirs.contains_key(path) {
                    return Err(clash(path));
                }
                self.blobs.insert(path.to_owned(), blob);
                Ok(())
            }
        }
    }
}

/// One entry of `git ls-tree -r`: a file (or submodule) at a path in a tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    /// Repository-relative path with `/` separators.
    pub path: String,
    /// Git file mode as git prints it: `100644` and `100755` are regular files, `120000` a
    /// symlink, `160000` a submodule.
    pub mode: String,
    /// The object id of the blob (or submodule commit).
    pub oid: String,
}

/// What `GitRepo::list_tree` found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TreeListing {
    pub entries: Vec<TreeEntry>,
    /// Raw paths that are not valid UTF-8 and so cannot be `TreeEntry` paths; the caller decides
    /// whether to warn and go on.
    pub unreadable: Vec<Vec<u8>>,
}

impl TreeEntry {
    /// Whether the entry is a regular file, which is what a model or source reader wants.
    pub fn is_regular_file(&self) -> bool {
        REGULAR_FILE_MODES.contains(&self.mode.as_str())
    }
}

/// A model read from a `.cel/` file set, with what the loader noticed.
#[derive(Clone, Debug)]
pub(crate) struct LoadedCel {
    pub model: Model,
    pub manifest: Option<Manifest>,
    pub rules: BTreeMap<RuleName, RuleDef>,
    pub warnings: Vec<String>,
}

/// Parses a `.cel/` file set. A directory without a manifest loads as legacy v0 with a
/// warning.
pub(crate) fn load_cel(files: &BTreeMap<String, String>) -> Result<LoadedCel, Error> {
    let loaded = deserialize_cel(files)?;
    let warnings = loaded
        .warnings
        .iter()
        .map(|warning| match warning {
            Warning::LegacyV0 => "no manifest: loaded as legacy format v0".to_owned(),
        })
        .collect();
    Ok(LoadedCel { model: loaded.cel.model, manifest: loaded.cel.manifest, rules: loaded.cel.rules, warnings })
}

type CelFiles = Arc<BTreeMap<String, String>>;

/// Insertion-ordered map with a size bound: inserting past the bound drops the oldest entry.
struct ReadCache {
    capacity: usize,
    entries: HashMap<TreeHash, CelFiles>,
    order: VecDeque<TreeHash>,
}

impl ReadCache {
    fn insert(&mut self, tree: TreeHash, files: CelFiles) {
        if self.entries.insert(tree.clone(), files).is_none() {
            self.order.push_back(tree);
        }
        while self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }
}

struct RepoInner {
    toplevel: PathBuf,
    git: GitConfig,
    fetch_git: GitConfig,
    ssh_keys: Option<Arc<SshKeys>>,
    cancel: CancelFlag,
    cache: Mutex<ReadCache>,
    uncached_reads: AtomicU64,
}

/// One git repository, read through the git CLI. Every command runs in the repository's top
/// level, which is fixed at construction: nothing else on disk is read except that directory's
/// `.cel/` (`working_tree_cel`). Cheap to clone; clones share the read cache.
///
/// Every revision handed to git is checked not to start with `-` and follows `--end-of-options`
/// where the command accepts it.
///
/// Only `fetch`, `fetch_refspecs` and `push_refspecs` talk to a remote, each under
/// `RepoConfig::fetch_timeout`. `fetch` (what the watcher runs) never pushes; a push happens only
/// when a model store's push, or the push of a layer, is asked for.
///
/// The read cache holds at most `RepoConfig::read_cache_entries` trees, evicting the oldest. A
/// tree whose git output exceeds the runner's output cap fails as `Extract(GitOutputTooLarge)`,
/// not as `GitFailed`.
#[derive(Clone)]
pub struct GitRepo {
    inner: Arc<RepoInner>,
    /// What reads of `.cel/` (committed or in the working tree) accept.
    limits: ModelLimits,
}

impl GitRepo {
    /// Fails with `InvalidConfig` when either config does not validate, and with `InvalidRepo`
    /// when `path` is not a directory inside a non-bare git work tree. The git timeout comes from
    /// `config`, the cache size and the fetch timeout from `repo_config`.
    pub fn new(path: &Path, config: &AppConfig, repo_config: &RepoConfig) -> Result<Self, Error> {
        config.validate()?;
        repo_config.validate()?;
        let cancel = CancelFlag::new();
        let git = GitConfig { timeout: config.git_timeout, cancel: Some(cancel.clone()), ..GitConfig::default() };
        let fetch_git = GitConfig {
            timeout: repo_config.fetch_timeout,
            user_config: true,
            cancel: Some(cancel.clone()),
            ..GitConfig::default()
        };
        Self::build(path, git, fetch_git, repo_config.ssh_keys.clone(), cancel, repo_config.read_cache_entries)
    }

    fn build(
        path: &Path,
        git: GitConfig,
        fetch_git: GitConfig,
        ssh_keys: Option<Arc<SshKeys>>,
        cancel: CancelFlag,
        cache_entries: usize,
    ) -> Result<Self, Error> {
        let invalid = |reason: String| Error::InvalidRepo { path: path.display().to_string(), reason };
        if !path.is_dir() {
            return Err(invalid("not a directory".to_owned()));
        }
        let args = ["rev-parse", "--show-toplevel"];
        let out = run_git(path, &args, &git).map_err(|e| match git_error(&args, git.timeout, e) {
            Error::GitFailed { stderr, .. } => invalid(stderr),
            other => other,
        })?;
        let text =
            String::from_utf8(out).map_err(|_| Error::NotUtf8("output of git rev-parse --show-toplevel".into()))?;
        let toplevel = PathBuf::from(text.trim_end_matches('\n'));
        let cache = ReadCache { capacity: cache_entries, entries: HashMap::new(), order: VecDeque::new() };
        Ok(Self {
            inner: Arc::new(RepoInner {
                toplevel,
                git,
                fetch_git,
                ssh_keys,
                cancel,
                cache: Mutex::new(cache),
                uncached_reads: AtomicU64::new(0),
            }),
            limits: ModelLimits::default(),
        })
    }

    /// The repository at `path`, with this one's deadlines, cache size and cancel switch. Fails
    /// like `new`.
    pub(crate) fn open_sibling(&self, path: &Path) -> Result<Self, Error> {
        self.open_sibling_under(path, self.inner.cancel.clone())
    }

    /// `open_sibling` with a cancel switch of its own.
    pub(crate) fn open_sibling_under(&self, path: &Path, cancel: CancelFlag) -> Result<Self, Error> {
        let capacity = self.cache().capacity;
        let under = |config: &GitConfig| GitConfig { cancel: Some(cancel.clone()), ..config.clone() };
        let (git, fetch_git) = (under(&self.inner.git), under(&self.inner.fetch_git));
        let sibling = Self::build(path, git, fetch_git, self.inner.ssh_keys.clone(), cancel, capacity)?;
        Ok(sibling.with_model_limits(self.limits))
    }

    /// This repository with reads of `.cel/` held to `limits`; the cache and every other
    /// setting are shared.
    pub fn with_model_limits(mut self, limits: ModelLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Initialises `path` (an existing, empty directory) as a new non-bare repository whose
    /// `origin` is `origin_url` and whose `cel.sidecar` setting is `marker`. Nothing is fetched
    /// and nothing is checked out; the repository's `HEAD` names the unborn branch `head_branch`.
    pub(crate) fn init_sibling(
        &self,
        path: &Path,
        origin_url: &str,
        head_branch: &str,
        marker: &str,
    ) -> Result<(), Error> {
        let steps = [
            vec!["init", "-q", "-b", head_branch],
            vec!["remote", "add", "--", REMOTE_NAME, origin_url],
            vec!["config", "--local", SIDECAR_MARKER_KEY, marker],
        ];
        for args in steps {
            run_git(path, &args, &self.inner.git).map_err(|e| git_error(&args, self.inner.git.timeout, e))?;
        }
        Ok(())
    }

    /// The value of the repository's own (not global) setting `key`.
    pub(crate) fn local_config(&self, key: &str) -> Result<Option<String>, Error> {
        self.git_probe(&["config", "--local", "--get", key])
    }

    /// True for a repository cloned with a depth: its history stops short, so ancestry questions
    /// about older commits have no answer.
    pub fn is_shallow(&self) -> Result<bool, Error> {
        Ok(self.git_text(&["rev-parse", "--is-shallow-repository"])?.trim() == "true")
    }

    /// The entries at the top of the tree of `commit`, not descending: a commit's own listing of
    /// what it holds. Fails with `InvalidRev`.
    pub(crate) fn root_entries(&self, commit: &str) -> Result<TreeListing, Error> {
        check_rev(commit)?;
        parse_listing(&self.git(&["ls-tree", "-z", "--end-of-options", commit])?)
    }

    /// The repository's own git directory (`.git`, or a linked worktree's private one), where
    /// local state that git does not track belongs.
    pub fn git_dir(&self) -> Result<PathBuf, Error> {
        Ok(PathBuf::from(self.git_text(&["rev-parse", "--absolute-git-dir"])?.trim_end_matches('\n')))
    }

    /// The git directory every worktree of the repository shares, where state that belongs to the
    /// project rather than to one checkout lives.
    pub fn common_git_dir(&self) -> Result<PathBuf, Error> {
        // git answers relative to where it runs, the top level, when that is the main checkout.
        let dir = self.git_text(&["rev-parse", "--git-common-dir"])?;
        Ok(self.toplevel().join(dir.trim_end_matches('\n')))
    }

    /// The repository's top level directory.
    pub fn toplevel(&self) -> &Path {
        &self.inner.toplevel
    }

    /// How this repository runs git: its timeout and output cap.
    pub fn git_config(&self) -> &GitConfig {
        &self.inner.git
    }

    /// How many times `read_cel` had to run git because the tree was not cached.
    pub fn uncached_reads(&self) -> u64 {
        self.inner.uncached_reads.load(Ordering::Relaxed)
    }

    pub(crate) fn git(&self, args: &[&str]) -> Result<Vec<u8>, Error> {
        run_git(&self.inner.toplevel, args, &self.inner.git).map_err(|e| git_error(args, self.inner.git.timeout, e))
    }

    fn git_text(&self, args: &[&str]) -> Result<String, Error> {
        let bytes = self.git(args)?;
        String::from_utf8(bytes).map_err(|_| Error::NotUtf8(format!("output of git {}", args.join(" "))))
    }

    /// Like `git_text`, but `None` when git exits with 1, which `--quiet` commands use for "no
    /// such thing".
    fn git_probe(&self, args: &[&str]) -> Result<Option<String>, Error> {
        match self.git_text(args) {
            Ok(text) => Ok(Some(text.trim_end().to_owned())),
            Err(Error::GitFailed { code: Some(NOT_FOUND_EXIT_CODE), .. }) => Ok(None),
            Err(other) => Err(other),
        }
    }

    /// The commit of local branch `name`, or `None` when there is no such branch.
    pub fn local_branch_commit(&self, name: &str) -> Result<Option<String>, Error> {
        check_rev(name)?;
        let reference = format!("{LOCAL_BRANCH_PREFIX}{name}");
        self.git_probe(&["rev-parse", "--verify", "--quiet", "--end-of-options", &reference])
    }

    /// The URL of the `origin` remote, or `None` when the repository has none.
    pub fn origin_url(&self) -> Result<Option<String>, Error> {
        self.git_probe(&["config", "--get", "remote.origin.url"])
    }

    /// The branch `HEAD` points at, also in a repository without commits. Fails with
    /// `DetachedHead` when `HEAD` names a commit.
    pub fn current_branch(&self) -> Result<String, Error> {
        let head = self.git_probe(&["symbolic-ref", "--quiet", "HEAD"])?.ok_or(Error::DetachedHead)?;
        head.strip_prefix(LOCAL_BRANCH_PREFIX).map(str::to_owned).ok_or(Error::DetachedHead)
    }

    /// The commit a layer name stands for: the local branch of that name, else the remote-tracking
    /// branch (`origin/x`), or `None`. The name `remotes/origin/x` always means the remote-tracking
    /// branch: it is how a remote layer is named when a local branch is literally called `origin/x`.
    pub fn branch_commit(&self, name: &str) -> Result<Option<String>, Error> {
        if let Some(commit) = self.local_branch_commit(name)? {
            return Ok(Some(commit));
        }
        check_rev(name)?;
        let remote_name = name.strip_prefix(REMOTE_LAYER_NAME_PREFIX).unwrap_or(name);
        let reference = format!("{REMOTE_BRANCH_PREFIX}{remote_name}");
        self.git_probe(&["rev-parse", "--verify", "--quiet", "--end-of-options", &reference])
    }

    /// The switch that stops the git command in progress, and every later one: once tripped (at
    /// shutdown) each command fails with `Extract(Cancelled)`. Killing a command is safe at any
    /// point: ref updates are single atomic `update-ref` transactions and objects are written
    /// whole or not at all. Shared by every clone of this `GitRepo`.
    pub fn cancel_handle(&self) -> CancelFlag {
        self.inner.cancel.clone()
    }

    /// Fails with `Extract(Cancelled)` once `cancel_handle` was tripped, so long sequences of
    /// commands can stop between steps without starting another one.
    pub fn check_cancelled(&self) -> Result<(), Error> {
        if self.inner.cancel.is_cancelled() {
            return Err(Error::Extract(cel_extract::Error::Cancelled { program: GIT_PROGRAM.to_owned() }));
        }
        Ok(())
    }

    /// Fetches `origin` (with `--prune` when `prune`, which also drops fetched cel copies that
    /// vanished upstream) under `RepoConfig::fetch_timeout`. Never pushes and never prompts. The
    /// only git command here that reads the user's git configuration, so credential helpers,
    /// `insteadOf` rewrites and `core.sshCommand` apply; ssh is told never to ask. Fails with
    /// `GitFailed` when there is no `origin`, it cannot be reached or it wants a prompt, with
    /// `GitTimeout` when the deadline passes and with `Extract(Cancelled)` when `cancel_handle` was
    /// tripped.
    pub fn fetch(&self, prune: bool) -> Result<(), Error> {
        let mut args = PROTOCOL_PINS.to_vec();
        args.extend(["fetch", "--quiet", "--no-recurse-submodules", "--no-auto-gc", "--no-auto-maintenance"]);
        if prune {
            args.push("--prune");
        }
        args.push(REMOTE_NAME);
        self.run_remote(REMOTE_NAME, &args)?;
        Ok(())
    }

    /// Moves the checked-out branch and its files forward to the copy of it fetched from `origin`.
    /// Does nothing when `origin` has no such branch or nothing newer. Fails with `GitFailed`, and
    /// changes nothing, when the branch has commits `origin` lacks and the other way round, or when
    /// a file edited here is in the way. Not cancellable: a checkout killed halfway leaves git's
    /// index lock behind, which would stop every later one.
    pub(crate) fn fast_forward_to_origin(&self) -> Result<(), Error> {
        let branch = self.current_branch()?;
        let upstream = format!("{ORIGIN_BRANCH_PREFIX}{branch}");
        if self.git_probe(&["rev-parse", "--verify", "--quiet", "--end-of-options", &upstream])?.is_none() {
            return Ok(());
        }
        let config = GitConfig { timeout: self.inner.fetch_git.timeout, cancel: None, ..self.inner.git.clone() };
        let args = ["-c", "advice.diverging=false", "merge", "--quiet", "--ff-only", "--no-autostash", &upstream];
        run_git(&self.inner.toplevel, &args, &config).map_err(|e| git_error(&args, config.timeout, e))?;
        Ok(())
    }

    /// Fetches exactly `refspecs` (`+<src>:<dst>`) from the remote `remote`, pruning the
    /// destinations whose source vanished, without reading or changing the repository's own
    /// fetch configuration. Same deadline, credentials and errors as `fetch`.
    pub(crate) fn fetch_refspecs(&self, remote: &str, refspecs: &[String]) -> Result<(), Error> {
        let mut args = PROTOCOL_PINS.to_vec();
        args.extend([
            "fetch",
            "--quiet",
            "--no-recurse-submodules",
            "--no-auto-gc",
            "--no-auto-maintenance",
            "--no-tags",
            "--prune",
            "--",
            remote,
        ]);
        args.extend(refspecs.iter().map(String::as_str));
        self.run_remote(remote, &args)?;
        Ok(())
    }

    /// Pushes `refspecs` to `remote`, a configured one or an address, in one atomic push that runs no
    /// hooks here, and returns what git and the host printed about it. Each of `leases` is a
    /// ref and the value the remote must hold for it (`None`: it must not exist); a push may
    /// overwrite a ref only if its lease holds. Fails with `StalePush` when a lease did not hold
    /// or a ref moved ahead meanwhile, with `PushRejected` naming the ref when the remote refused
    /// for another reason, and with the git error otherwise. Same deadline, credentials and
    /// errors as `fetch`.
    pub(crate) fn push_refspecs(
        &self,
        remote: &str,
        leases: &[(&str, Option<&str>)],
        refspecs: &[String],
    ) -> Result<String, Error> {
        let leases: Vec<String> = leases
            .iter()
            .map(|(lease_ref, expected)| format!("--force-with-lease={lease_ref}:{}", expected.unwrap_or("")))
            .collect();
        let mut args = PROTOCOL_PINS.to_vec();
        args.extend(["push", "--porcelain", "--atomic", "--no-verify"]);
        args.extend(leases.iter().map(String::as_str));
        args.extend(["--", remote]);
        args.extend(refspecs.iter().map(String::as_str));
        self.with_access(remote, |config| {
            let output = run_git_output(&self.inner.toplevel, &args, config)
                .map_err(|e| git_error(&args, self.inner.fetch_git.timeout, e))?;
            match output.code {
                Some(0) => Ok(String::from_utf8_lossy(&output.stderr).into_owned()),
                Some(PUSH_REFUSED_EXIT_CODE) => {
                    Err(push_refusal(&String::from_utf8_lossy(&output.stdout), &output.stderr))
                }
                code => Err(Error::GitFailed {
                    command: args.join(" "),
                    code,
                    stderr: redact_userinfo(String::from_utf8_lossy(&output.stderr).trim()),
                }),
            }
        })
    }

    /// The keys tried on this repository's ssh remotes.
    pub(crate) fn ssh_keys(&self) -> Option<&SshKeys> {
        self.inner.ssh_keys.as_deref()
    }

    /// Runs `attempt`, which talks to `remote`, on the credential-capable configuration, with the
    /// stored ssh keys when there are any and the remote has an ssh address.
    fn with_access<T>(&self, remote: &str, attempt: impl Fn(&GitConfig) -> Result<T, Error>) -> Result<T, Error> {
        let config = &self.inner.fetch_git;
        let Some(keys) = self.ssh_keys() else {
            return attempt(config);
        };
        let url = self.git_probe(&["config", "--get", &format!("remote.{remote}.url")])?;
        keys.run(url.as_deref().unwrap_or(remote), config, attempt)
    }

    /// Runs a command that talks to `remote`; see `with_access`. The errors carry git's own text, which
    /// may quote a URL: its userinfo is removed.
    fn run_remote(&self, remote: &str, args: &[&str]) -> Result<Vec<u8>, Error> {
        self.with_access(remote, |config| {
            run_git(&self.inner.toplevel, args, config).map_err(|e| {
                match git_error(args, self.inner.fetch_git.timeout, e) {
                    Error::GitFailed { command, code, stderr } => {
                        Error::GitFailed { command, code, stderr: redact_userinfo(&stderr) }
                    }
                    other => other,
                }
            })
        })
    }

    /// Every hidden cel ref, local and fetched from `origin`, ordered by ref name. See
    /// `cel_refs_of`.
    pub fn cel_refs(&self) -> Result<Vec<CelRef>, Error> {
        self.cel_refs_of(REMOTE_NAME)
    }

    /// Every hidden cel ref, local and fetched from `remote`, ordered by ref name. A ref whose
    /// layer name is not valid UTF-8 is left out: only the layer store writes these namespaces,
    /// and it writes valid names, so such a ref is foreign and cannot be a layer.
    pub fn cel_refs_of(&self, remote: &str) -> Result<Vec<CelRef>, Error> {
        let namespaces: [(String, CelRefKind, bool); 4] = [
            (CEL_LAYERS_PREFIX.to_owned(), CelRefKind::Layer, false),
            (CEL_DRAFTS_PREFIX.to_owned(), CelRefKind::Draft, false),
            (remote_layers_prefix(remote), CelRefKind::Layer, true),
            (remote_drafts_prefix(remote), CelRefKind::Draft, true),
        ];
        let prefixes: Vec<&str> = namespaces.iter().map(|(prefix, ..)| prefix.as_str()).collect();
        let mut found = Vec::new();
        for (reference, commit) in self.refs_under(&prefixes)? {
            let (name, kind, fetched) = namespaces
                .iter()
                .find_map(|(prefix, kind, fetched)| {
                    reference.strip_prefix(prefix.as_str()).map(|n| (n, *kind, *fetched))
                })
                .ok_or_else(|| Error::GitOutput {
                    command: "for-each-ref".to_owned(),
                    reason: format!("{reference:?} is under none of the asked prefixes"),
                })?;
            found.push(CelRef { name: name.to_owned(), kind, fetched, commit });
        }
        Ok(found)
    }

    /// Every ref under any of `prefixes` (each ending in `/`) as `(full ref name, commit)`,
    /// ordered by ref name. A ref whose name is not valid UTF-8 is left out: cel only writes
    /// valid names, so such a ref is foreign.
    pub(crate) fn refs_under(&self, prefixes: &[&str]) -> Result<Vec<(String, String)>, Error> {
        let mut args = vec!["for-each-ref", "--format=%(refname)%00%(objectname)"];
        args.extend_from_slice(prefixes);
        let output = self.git(&args)?;
        let unexpected = |line: &[u8]| Error::GitOutput {
            command: "for-each-ref".to_owned(),
            reason: format!("bad line {:?}", String::from_utf8_lossy(line)),
        };
        let mut found = Vec::new();
        for line in output.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
            let split = line.iter().position(|b| *b == 0).ok_or_else(|| unexpected(line))?;
            let commit = std::str::from_utf8(&line[split + 1..]).map_err(|_| unexpected(line))?;
            if let Ok(reference) = std::str::from_utf8(&line[..split]) {
                found.push((reference.to_owned(), commit.to_owned()));
            }
        }
        Ok(found)
    }

    /// The commit `refname` (a full ref name) points at, or `None` when it does not exist.
    pub(crate) fn ref_commit(&self, refname: &str) -> Result<Option<String>, Error> {
        self.git_probe(&["rev-parse", "--verify", "--quiet", "--end-of-options", refname])
    }

    /// Writes `bytes` as a blob and returns its id.
    pub(crate) fn write_blob(&self, bytes: &[u8]) -> Result<String, Error> {
        self.write_object(&["hash-object", "-w", "--stdin"], bytes)
    }

    /// Writes one tree of `(name, kind, object id)` entries (blobs as regular files) and returns
    /// its id. `mktree` sorts the entries, so their order does not matter.
    pub(crate) fn write_tree(&self, entries: &[(&str, TreeKind, &str)]) -> Result<String, Error> {
        let listing: String = entries
            .iter()
            .map(|(name, kind, id)| match kind {
                TreeKind::Blob => format!("100644 blob {id}\t{name}\n"),
                TreeKind::Tree => format!("040000 tree {id}\t{name}\n"),
            })
            .collect();
        self.write_object(&["mktree"], listing.as_bytes())
    }

    /// Writes the tree `{".cel": <files>}` and returns `(root tree, .cel tree)`. Nested
    /// directories are written bottom-up, one `mktree` each. A file whose text equals the one in
    /// `reuse` keeps that blob id; every other file is one `hash-object`.
    ///
    /// shortcut: one process per changed file; switch to a single `git fast-import` when
    /// importing a large model is too slow.
    pub(crate) fn write_cel_tree(
        &self,
        files: &BTreeMap<String, String>,
        reuse: &ReusableBlobs,
    ) -> Result<(String, String), Error> {
        let mut root = DirNode::default();
        for (path, text) in files.iter() {
            let blob = match reuse.blob_of(path, text) {
                Some(id) => id.to_owned(),
                None => self.write_blob(text.as_bytes())?,
            };
            let relative = path
                .strip_prefix(CEL_DIR_PREFIX)
                .ok_or(Error::InvalidPath { path: path.clone(), reason: "must be under .cel/" })?;
            root.insert(relative, blob)?;
        }
        let cel = self.write_dir(&root)?;
        let top = self.write_tree(&[(CEL_DIR, TreeKind::Tree, cel.as_str())])?;
        Ok((top, cel))
    }

    fn write_dir(&self, dir: &DirNode) -> Result<String, Error> {
        let mut children = Vec::new();
        for (name, sub) in &dir.dirs {
            children.push((name.clone(), TreeKind::Tree, self.write_dir(sub)?));
        }
        children.extend(dir.blobs.iter().map(|(name, id)| (name.clone(), TreeKind::Blob, id.clone())));
        let entries: Vec<(&str, TreeKind, &str)> =
            children.iter().map(|(name, kind, id)| (name.as_str(), *kind, id.as_str())).collect();
        self.write_tree(&entries)
    }

    /// Writes a commit on top of `parent` that differs from it only in `.cel/`, which holds `files`.
    /// Returns the commit and the id of its `.cel` tree. No ref moves and the working tree is left alone.
    pub(crate) fn commit_cel_onto(
        &self,
        parent: &str,
        files: &BTreeMap<String, String>,
        author: &str,
        when_millis: u64,
        message: &str,
    ) -> Result<(String, String), Error> {
        check_rev(parent)?;
        let (_, cel) = self.write_cel_tree(files, &self.reusable_blobs(parent)?)?;
        // Kept as bytes: a repository may hold names that are not text.
        let mut listing = Vec::new();
        for entry in self.git(&["ls-tree", "-z", "--full-tree", "--end-of-options", parent])?.split(|b| *b == 0) {
            let name = entry.iter().position(|b| *b == b'\t').map(|tab| &entry[tab + 1..]);
            if name.is_some_and(|name| name != CEL_DIR.as_bytes()) {
                listing.extend_from_slice(entry);
                listing.push(0);
            }
        }
        listing.extend_from_slice(format!("040000 tree {cel}\t{CEL_DIR}\0").as_bytes());
        let root = self.write_object(&["mktree", "-z"], &listing)?;
        Ok((self.write_commit_as(author, &root, &[parent], when_millis, message)?, cel))
    }

    /// Writes a commit of `tree` (with `parents`) authored and committed as the fixed store
    /// identity at `when_millis`, UTC. Built as text and checked by `hash-object`, so neither the
    /// user's git config nor the environment can change it: the same input is the same commit.
    pub(crate) fn write_commit(
        &self,
        tree: &str,
        parents: &[&str],
        when_millis: u64,
        message: &str,
    ) -> Result<String, Error> {
        self.write_commit_as(STORE_IDENT, tree, parents, when_millis, message)
    }

    /// `write_commit` by `ident`, a `Name <email>`.
    fn write_commit_as(
        &self,
        ident: &str,
        tree: &str,
        parents: &[&str],
        when_millis: u64,
        message: &str,
    ) -> Result<String, Error> {
        let stamp = format!("{ident} {} +0000", when_millis / 1000);
        let parents: String = parents.iter().map(|p| format!("parent {p}\n")).collect();
        let text = format!("tree {tree}\n{parents}author {stamp}\ncommitter {stamp}\n\n{message}\n");
        self.write_object(&["hash-object", "-t", "commit", "-w", "--stdin"], text.as_bytes())
    }

    /// The message of `commit`, as written. Fails with `GitOutput` when the object is not a commit
    /// and with `NotUtf8` when the message is not text.
    pub(crate) fn commit_message(&self, commit: &str) -> Result<String, Error> {
        check_rev(commit)?;
        let object = self
            .cat_file_batch(&[commit.to_owned()])?
            .pop()
            .flatten()
            .filter(|object| object.kind == "commit")
            .ok_or_else(|| batch_error(format!("{commit} is not a commit")))?;
        let text = String::from_utf8(object.bytes).map_err(|_| Error::NotUtf8(format!("message of {commit}")))?;
        Ok(text.split_once("\n\n").map_or(String::new(), |(_, message)| message.to_owned()))
    }

    fn write_object(&self, args: &[&str], input: &[u8]) -> Result<String, Error> {
        let out = run_git_with_input(&self.inner.toplevel, args, input, &self.inner.git)
            .map_err(|e| git_error(args, self.inner.git.timeout, e))?;
        let text = String::from_utf8(out).map_err(|_| Error::NotUtf8(format!("output of git {}", args.join(" "))))?;
        let id = text.trim_end();
        id.parse::<TreeHash>()
            .map(|hash| hash.to_string())
            .map_err(|_| Error::GitOutput { command: args.join(" "), reason: format!("{id:?} is not an object id") })
    }

    /// Applies `edits` as one atomic `git update-ref --stdin` transaction: either every edit
    /// happens or none does. `Conflict` means some ref did not hold what its edit expected;
    /// nothing changed. A failure for any other reason (a file where a directory is needed, an
    /// unwritable repository) is the git error.
    pub(crate) fn transact(&self, edits: &[RefEdit<'_>]) -> Result<RefSwap, Error> {
        let mut script = String::from("start\n");
        // The all-zero id says "no such ref"; its length is the repository's hash length.
        let id_len = edits.iter().find_map(RefEdit::id_len).unwrap_or(SHA1_HEX_LEN);
        let zero = "0".repeat(id_len);
        for edit in edits {
            match edit {
                RefEdit::Set { refname, new, expected } => {
                    script.push_str(&format!("update {refname} {new} {}\n", expected.unwrap_or(&zero)));
                }
                RefEdit::Delete { refname, expected } => script.push_str(&format!("delete {refname} {expected}\n")),
                RefEdit::Absent { refname } => script.push_str(&format!("verify {refname} {zero}\n")),
            }
        }
        script.push_str("prepare\ncommit\n");
        let args = ["update-ref", "--stdin", "--no-deref"];
        match run_git_with_input(&self.inner.toplevel, &args, script.as_bytes(), &self.inner.git) {
            Ok(_) => Ok(RefSwap::Done),
            // git reports a lost race and a real failure alike as exit 128, so the refs
            // themselves tell them apart.
            Err(failure @ cel_extract::Error::GitFailed { .. }) => {
                for edit in edits {
                    if self.ref_commit(edit.refname())?.as_deref() != edit.expected() {
                        return Ok(RefSwap::Conflict);
                    }
                }
                Err(git_error(&args, self.inner.git.timeout, failure))
            }
            Err(other) => Err(git_error(&args, self.inner.git.timeout, other)),
        }
    }

    /// The commit `HEAD` points at.
    pub fn head_commit(&self) -> Result<String, Error> {
        Ok(self.git_text(&["rev-parse", "--verify", "--end-of-options", "HEAD"])?.trim_end().to_owned())
    }

    /// Name of the default branch, first match wins: `override_`, `manifest_value`, the target of
    /// `origin/HEAD`, `main`, `master`. The first two must name an existing local branch (else
    /// `BranchNotFound`); the rest are skipped when their branch does not exist. Fails with
    /// `NoDefaultBranch` when nothing matches.
    pub fn default_branch(&self, manifest_value: Option<&str>, override_: Option<&str>) -> Result<String, Error> {
        if let Some(named) = override_.or(manifest_value) {
            return match self.local_branch_commit(named)? {
                Some(_) => Ok(named.to_owned()),
                None => Err(Error::BranchNotFound(named.to_owned())),
            };
        }
        let origin_head = self.git_probe(&["symbolic-ref", "--quiet", ORIGIN_HEAD_REF])?;
        let origin_target = origin_head.as_deref().and_then(|target| target.strip_prefix(ORIGIN_BRANCH_PREFIX));
        for candidate in origin_target.into_iter().chain(CONVENTIONAL_DEFAULTS) {
            if self.local_branch_commit(candidate)?.is_some() {
                return Ok(candidate.to_owned());
            }
        }
        Err(Error::NoDefaultBranch)
    }

    /// The branch `origin` is followed on and its commit, both as last fetched: `named`, else the
    /// target of `origin/HEAD`, `main`, `master`. Unlike `default_branch` it needs no local branch.
    /// Fails with `BranchNotFound` when `origin` has no branch `named`, and with `NoDefaultBranch`
    /// when nothing matches.
    pub(crate) fn origin_branch(&self, named: Option<&str>) -> Result<(String, String), Error> {
        let commit = |branch: &str| {
            check_rev(branch)?;
            let reference = format!("{ORIGIN_BRANCH_PREFIX}{branch}");
            self.git_probe(&["rev-parse", "--verify", "--quiet", "--end-of-options", &reference])
        };
        if let Some(named) = named {
            let commit = commit(named)?.ok_or_else(|| Error::BranchNotFound(named.to_owned()))?;
            return Ok((named.to_owned(), commit));
        }
        let origin_head = self.git_probe(&["symbolic-ref", "--quiet", ORIGIN_HEAD_REF])?;
        let origin_target = origin_head.as_deref().and_then(|target| target.strip_prefix(ORIGIN_BRANCH_PREFIX));
        for candidate in origin_target.into_iter().chain(CONVENTIONAL_DEFAULTS) {
            if let Some(commit) = commit(candidate)? {
                return Ok((candidate.to_owned(), commit));
            }
        }
        Err(Error::NoDefaultBranch)
    }

    /// Whether `folder` is a directory in `commit`.
    pub(crate) fn has_folder(&self, commit: &str, folder: &str) -> Result<bool, Error> {
        check_rev(commit)?;
        Ok(!self.git(&["ls-tree", "-d", "--name-only", "--full-tree", commit, "--", folder])?.is_empty())
    }

    /// Local branches, plus remote-tracking ones (`origin/x`, never `*/HEAD`) when
    /// `include_remote`. A ref whose name is not UTF-8 is listed under `unreadable` instead of
    /// failing the call.
    pub fn branches(&self, include_remote: bool) -> Result<BranchListing, Error> {
        let mut args = vec!["for-each-ref", "--format=%(refname)%00%(objectname)", "refs/heads"];
        if include_remote {
            args.push("refs/remotes");
        }
        parse_refs(&self.git(&args)?, &args.join(" "))
    }

    /// The hash of `.cel` as committed at `rev`, or `None` when that commit has no `.cel`.
    pub fn cel_tree(&self, rev: &str) -> Result<Option<TreeHash>, Error> {
        check_rev(rev)?;
        let spec = format!("{rev}:{CEL_DIR}");
        // `--quiet` makes rev-parse exit 1, silently, exactly when `<rev>:.cel` does not name an
        // object: the commit has no `.cel`. Other failures (bad rev, corrupt repo) exit 128.
        self.git_probe(&["rev-parse", "--verify", "--quiet", "--end-of-options", &spec])?
            .map(|hash| hash.parse())
            .transpose()
    }

    /// Every file of the `.cel` tree `tree`, keyed `.cel/<path>`, in two git processes
    /// (`ls-tree`, then one `cat-file --batch`). Results are cached by tree hash. Fails with
    /// `UnsupportedEntry` naming the path of any entry that is not a regular file (a symlink or
    /// submodule), the same refusal `DirSource` makes, and with `NotUtf8` for a path or file that
    /// is not UTF-8.
    pub fn read_cel(&self, tree: &TreeHash) -> Result<CelFiles, Error> {
        if let Some(files) = self.cache().entries.get(tree).cloned() {
            self.limits.check(&files)?;
            return Ok(files);
        }
        self.inner.uncached_reads.fetch_add(1, Ordering::Relaxed);
        let listing = self.git(&["ls-tree", "-r", "-z", "--full-tree", tree.as_str()])?;
        let TreeListing { entries, unreadable } = parse_listing(&listing)?;
        if let Some(path) = unreadable.first() {
            return Err(Error::NotUtf8(String::from_utf8_lossy(path).into_owned()));
        }
        if let Some(entry) = entries.iter().find(|entry| !entry.is_regular_file()) {
            return Err(Error::UnsupportedEntry(format!("{CEL_DIR}/{}", entry.path)));
        }
        self.limits.check_count(entries.len())?;
        if entries.iter().any(|entry| entry.path.matches('/').count() >= self.limits.max_depth) {
            return Err(Error::ModelTooLarge { what: "directory levels", limit: self.limits.max_depth as u64 });
        }
        let requests: Vec<String> = entries.iter().map(|entry| entry.oid.clone()).collect();
        let objects = self.cat_file_batch(&requests)?;
        let mut files = BTreeMap::new();
        for (entry, object) in entries.iter().zip(objects) {
            let key = format!("{CEL_DIR}/{}", entry.path);
            let bytes = match object {
                Some(object) if object.kind == "blob" && object.id == entry.oid => object.bytes,
                _ => return Err(batch_error(format!("no blob for {}", entry.oid))),
            };
            files.insert(key.clone(), String::from_utf8(bytes).map_err(|_| Error::NotUtf8(key))?);
        }
        self.limits.check(&files)?;
        let files = Arc::new(files);
        self.cache().insert(tree.clone(), Arc::clone(&files));
        Ok(files)
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, ReadCache> {
        // A panic while holding the lock cannot leave the map and its order out of step for long
        // enough to matter: the worst case is one entry evicted late.
        self.inner.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The full hash of the commit `rev` names. Fails with `InvalidRev`, or `GitFailed` when `rev`
    /// does not name a commit.
    pub fn resolve_commit(&self, rev: &str) -> Result<String, Error> {
        check_rev(rev)?;
        let spec = format!("{rev}^{{commit}}");
        Ok(self.git_text(&["rev-parse", "--verify", "--end-of-options", &spec])?.trim_end().to_owned())
    }

    /// Every file at or under `paths` in the tree of `commit` (the whole tree when `paths` is
    /// empty), recursively and with full paths, as `git ls-tree -r`. Nothing is refused: symlinks
    /// and submodules are listed with their `mode` for the caller to judge, and a path that is
    /// not UTF-8 goes to `unreadable` instead of failing the listing. A symlink is listed with
    /// mode `120000`. Fails with `InvalidRev`, and with `InvalidPath` for a path that does not
    /// pass the same check `read_blobs` applies (see `check_repo_path`: relative, no `:` prefix,
    /// no empty, `.` or `..` component).
    pub fn list_tree(&self, commit: &str, paths: &[&str]) -> Result<TreeListing, Error> {
        check_rev(commit)?;
        for path in paths {
            check_repo_path(path)?;
        }
        let mut args = vec!["ls-tree", "-r", "-z", "--full-tree", "--end-of-options", commit];
        if !paths.is_empty() {
            args.push("--");
            args.extend(paths);
        }
        parse_listing(&self.git(&args)?)
    }

    /// The bytes of each path as committed at `commit`, in one `cat-file --batch` after resolving
    /// the commit. A path maps to `None` when it is not a blob there (missing, a directory, a
    /// submodule). A symlink is a blob whose bytes are its target text; check its mode with
    /// `list_tree` first to refuse it. Contents are bytes: a file that is not UTF-8 is the
    /// caller's decision. Fails with `InvalidRev`, `InvalidPath` for any path `list_tree` would
    /// refuse (including one with a line break, which `cat-file --batch` cannot be asked for),
    /// and git errors, including for a `commit` that does not exist.
    pub fn read_blobs(&self, commit: &str, paths: &[String]) -> Result<BTreeMap<String, Option<Vec<u8>>>, Error> {
        for path in paths {
            check_repo_path(path)?;
        }
        let mut blobs: BTreeMap<String, Option<Vec<u8>>> = paths.iter().map(|path| (path.clone(), None)).collect();
        let askable: Vec<&String> = blobs.keys().collect();
        if askable.is_empty() {
            return Ok(blobs);
        }
        let commit = self.resolve_commit(commit)?;
        let requests: Vec<String> = askable.iter().map(|path| format!("{commit}:{path}")).collect();
        let found = self.cat_file_batch(&requests)?;
        let askable: Vec<String> = askable.into_iter().cloned().collect();
        for (path, object) in askable.into_iter().zip(found) {
            if let Some(object) = object.filter(|object| object.kind == "blob") {
                blobs.insert(path, Some(object.bytes));
            }
        }
        Ok(blobs)
    }

    /// One `git cat-file --batch` process answering every request (an object id or a
    /// `<rev>:<path>` spec, none containing a line break), in request order; `None` for an
    /// object that does not exist.
    fn cat_file_batch(&self, requests: &[String]) -> Result<Vec<Option<BatchObject>>, Error> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let args = ["cat-file", "--batch"];
        let mut input = Vec::new();
        for request in requests {
            input.extend_from_slice(request.as_bytes());
            input.push(b'\n');
        }
        let output = run_git_with_input(&self.inner.toplevel, &args, &input, &self.inner.git)
            .map_err(|e| git_error(&args, self.inner.git.timeout, e))?;
        parse_batch(&output, requests.len())
    }

    /// True when `commit` is `of` or reachable from it (`git merge-base --is-ancestor`).
    pub fn is_ancestor(&self, commit: &str, of: &str) -> Result<bool, Error> {
        check_rev(commit)?;
        check_rev(of)?;
        match self.git(&["merge-base", "--is-ancestor", "--end-of-options", commit, of]) {
            Ok(_) => Ok(true),
            Err(Error::GitFailed { code: Some(NOT_FOUND_EXIT_CODE), .. }) => Ok(false),
            Err(other) => Err(other),
        }
    }

    /// Whether merging `commit` into `main` would change nothing, which also holds after a squash or
    /// rebase merge, where `commit` itself never becomes part of `main`.
    pub(crate) fn has_all_of(&self, main: &str, commit: &str) -> Result<bool, Error> {
        if self.is_ancestor(commit, main)? {
            return Ok(true);
        }
        let merged = match self.git(&["merge-tree", "--write-tree", "--no-messages", "--end-of-options", main, commit])
        {
            Ok(tree) => tree,
            // It conflicts with `main`, so something on it is not there.
            Err(Error::GitFailed { code: Some(NOT_FOUND_EXIT_CODE), .. }) => return Ok(false),
            Err(other) => return Err(other),
        };
        let tree = self.git(&["rev-parse", "--verify", "--end-of-options", &format!("{main}^{{tree}}")])?;
        Ok(merged.trim_ascii_end() == tree.trim_ascii_end())
    }

    /// The blobs of the model committed at `commit`, for `write_cel_tree`; empty when that
    /// commit holds no `.cel`.
    pub(crate) fn reusable_blobs(&self, commit: &str) -> Result<ReusableBlobs, Error> {
        let Some(tree) = self.cel_tree(commit)? else {
            return Ok(ReusableBlobs::default());
        };
        let texts = self.read_cel(&tree)?;
        let oids = self.list_tree(commit, &[CEL_DIR])?.entries.into_iter().map(|e| (e.path, e.oid)).collect();
        Ok(ReusableBlobs { texts, oids })
    }

    /// Whether `sha` names a commit in this repository.
    pub fn commit_exists(&self, sha: &str) -> Result<bool, Error> {
        check_rev(sha)?;
        let spec = format!("{sha}^{{commit}}");
        Ok(self.git_probe(&["rev-parse", "--verify", "--quiet", "--end-of-options", &spec])?.is_some())
    }

    /// The best common ancestor of two commits, or `None` when their histories are unrelated.
    pub fn merge_base(&self, a: &str, b: &str) -> Result<Option<String>, Error> {
        check_rev(a)?;
        check_rev(b)?;
        self.git_probe(&["merge-base", "--end-of-options", a, b])
    }

    /// How many commits are reachable from `head` and not from `base`; with `folder`, only those that
    /// change something in it.
    pub fn count_commits(&self, base: &str, head: &str, folder: Option<&str>) -> Result<usize, Error> {
        check_rev(base)?;
        check_rev(head)?;
        let range = format!("{base}..{head}");
        // A folder is literal, never a pattern: `is_folder` refused those when the manifest was read.
        let mut args = vec!["rev-list", "--count", "--end-of-options", &range, "--"];
        args.extend(folder);
        let text = self.git_text(&args)?;
        text.trim().parse().map_err(|_| Error::GitOutput {
            command: "rev-list --count".to_owned(),
            reason: format!("{:?} is not a number", text.trim()),
        })
    }

    /// `(stable patch id, commit)` for up to `max` commits of `range`, newest first, in one
    /// `git log -p | git patch-id --stable`. A commit with an empty diff (a merge, say) has no
    /// patch id and is left out. Two commits with one patch id make the same change.
    pub fn patch_ids(&self, range: &str, max: usize) -> Result<Vec<(String, String)>, Error> {
        check_rev(range)?;
        let limit = format!("--max-count={max}");
        let log = self.git(&[
            "log",
            "-p",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-show-signature",
            "--no-notes",
            "--format=medium",
            &limit,
            "--end-of-options",
            range,
        ])?;
        let args = ["patch-id", "--stable"];
        let output = run_git_with_input(&self.inner.toplevel, &args, &log, &self.inner.git)
            .map_err(|e| git_error(&args, self.inner.git.timeout, e))?;
        let text = String::from_utf8(output).map_err(|_| Error::NotUtf8("output of git patch-id".into()))?;
        text.lines()
            .map(|line| {
                line.split_once(' ').map(|(id, commit)| (id.to_owned(), commit.to_owned())).ok_or_else(|| {
                    Error::GitOutput { command: "patch-id".to_owned(), reason: format!("bad line {line:?}") }
                })
            })
            .collect()
    }

    /// The uncommitted `.cel/` of the working tree, keyed `.cel/<path>`, or `None` when the
    /// directory does not exist. Symlinks and special files are refused as `DirSource` does.
    pub fn working_tree_cel(&self) -> Result<Option<BTreeMap<String, String>>, Error> {
        self.cel_dir_of(&self.inner.toplevel)
    }

    /// `working_tree_cel` for the checkout at `root` (a linked worktree of this repository),
    /// held to the same model limits and refusals.
    pub(crate) fn cel_dir_of(&self, root: &Path) -> Result<Option<BTreeMap<String, String>>, Error> {
        match read_cel_dir(root, &self.limits) {
            Ok(files) => Ok(Some(files)),
            Err(Error::MissingCel(_)) => Ok(None),
            Err(other) => Err(other),
        }
    }
}

/// Why `git push --porcelain` says a ref was refused when a lease or a fast-forward check failed.
const STALE_PUSH_REASONS: [&str; 3] = ["stale info", "fetch first", "non-fast-forward"];
/// What git says about the refs an atomic push did not even try after another one failed.
const ATOMIC_COLLATERAL: &str = "atomic push fail";

/// The error for a push git refused (exit status 1). The per-ref verdicts are on stdout in the
/// porcelain format: `!<TAB><from>:<to><TAB>[rejected] (<reason>)`. The first refusal that is not
/// collateral of the atomic push names the cause. Without any verdict line (a refusal git did not
/// report per ref) the first lines of `stderr` explain it.
fn push_refusal(stdout: &str, stderr: &[u8]) -> Error {
    let refused: Vec<(&str, &str)> = stdout
        .lines()
        .filter_map(|line| {
            let mut fields = line.strip_prefix('!')?.split('\t').skip(1);
            let reference = fields.next()?.rsplit_once(':').map_or("", |(_, to)| to);
            let reason = fields.next()?.rsplit_once('(').map_or("", |(_, reason)| reason.trim_end_matches(')'));
            Some((reference, reason))
        })
        .collect();
    let cause = refused.iter().find(|(_, reason)| !reason.contains(ATOMIC_COLLATERAL)).or(refused.first());
    match cause {
        Some((_, reason)) if STALE_PUSH_REASONS.contains(reason) => {
            Error::StalePush { pulled_serial: None, remote_serial: None }
        }
        Some((reference, reason)) => {
            Error::PushRejected { reference: (*reference).to_owned(), reason: (*reason).to_owned() }
        }
        None => {
            let text = redact_userinfo(&String::from_utf8_lossy(stderr));
            let shown = text.lines().take(MAX_REFUSAL_LINES).map(str::trim).collect::<Vec<_>>().join("; ");
            Error::PushRejected { reference: String::new(), reason: shown }
        }
    }
}

/// `text` with the userinfo of every URL in it removed: git quotes the URLs it fails on.
pub(crate) fn redact_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        if word.contains("://") {
            out.push_str(&strip_userinfo(word));
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    for c in text.chars() {
        if c.is_whitespace() || matches!(c, '\'' | '"') {
            flush(&mut word, &mut out);
            out.push(c);
        } else {
            word.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

/// Checks a repository-relative path before it is given to git. Accepted: `a/b.ts`, a plain
/// `/`-separated list of non-empty components. Refused: empty, absolute, starting with `:` (git
/// pathspec magic such as `:(top)a` or `:!a`; a file literally named that way is unreachable),
/// containing NUL or a line break (a line break cannot be sent through `cat-file --batch`),
/// and any empty, `.` or `..` component, which also rules out a trailing `/` and `a//b`.
pub(crate) fn check_repo_path(path: &str) -> Result<(), Error> {
    let reason = if path.is_empty() {
        "must not be empty"
    } else if path.starts_with('/') {
        "must be relative to the repository"
    } else if path.starts_with(':') {
        "must not start with ':' (git pathspec magic)"
    } else if path.contains(['\0', '\n']) {
        "must not contain NUL or a line break"
    } else if path.split('/').any(|component| matches!(component, "" | "." | "..")) {
        "must not have empty, '.' or '..' components or a trailing '/'"
    } else {
        return Ok(());
    };
    Err(Error::InvalidPath { path: path.to_owned(), reason })
}

fn check_rev(rev: &str) -> Result<(), Error> {
    if rev.is_empty() || rev.starts_with('-') || rev.contains(['\n', '\r']) {
        return Err(Error::InvalidRev { rev: rev.to_owned() });
    }
    Ok(())
}

/// Parses `for-each-ref` output, one `<refname>\0<object>` line per ref, byte-wise so a ref name
/// that is not UTF-8 costs only itself.
fn parse_refs(output: &[u8], command: &str) -> Result<BranchListing, Error> {
    let unexpected = |line: &[u8]| Error::GitOutput {
        command: command.to_owned(),
        reason: format!("bad line {:?}", String::from_utf8_lossy(line)),
    };
    let mut listing = BranchListing::default();
    for line in output.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
        let split = line.iter().position(|b| *b == 0).ok_or_else(|| unexpected(line))?;
        let commit = std::str::from_utf8(&line[split + 1..]).map_err(|_| unexpected(line))?;
        let Ok(reference) = std::str::from_utf8(&line[..split]) else {
            listing.unreadable.push(String::from_utf8_lossy(&line[..split]).into_owned());
            continue;
        };
        let (name, is_remote) = if let Some(name) = reference.strip_prefix(LOCAL_BRANCH_PREFIX) {
            (name, false)
        } else if let Some(name) = reference.strip_prefix(REMOTE_BRANCH_PREFIX) {
            if name.ends_with("/HEAD") {
                continue;
            }
            (name, true)
        } else {
            return Err(unexpected(line));
        };
        listing.branches.push(Branch { name: name.to_owned(), commit: commit.to_owned(), is_remote });
    }
    Ok(listing)
}

/// Parses `ls-tree -r -z` output. Each entry is `<mode> <type> <object>\t<path>\0`.
fn parse_listing(listing: &[u8]) -> Result<TreeListing, Error> {
    let bad = |reason: &str| Error::GitOutput { command: "ls-tree".to_owned(), reason: reason.to_owned() };
    let mut found = TreeListing::default();
    for entry in listing.split(|b| *b == 0).filter(|entry| !entry.is_empty()) {
        let tab = entry.iter().position(|b| *b == b'\t').ok_or_else(|| bad("entry without a tab"))?;
        let meta = std::str::from_utf8(&entry[..tab]).map_err(|_| bad("entry header is not text"))?;
        let mut fields = meta.split(' ');
        let (Some(mode), Some(_kind), Some(oid), None) = (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(bad("entry header is not <mode> <type> <object>"));
        };
        match std::str::from_utf8(&entry[tab + 1..]) {
            Ok(path) => {
                found.entries.push(TreeEntry { path: path.to_owned(), mode: mode.to_owned(), oid: oid.to_owned() });
            }
            Err(_) => found.unreadable.push(entry[tab + 1..].to_vec()),
        }
    }
    Ok(found)
}

/// An object `cat-file --batch` printed.
struct BatchObject {
    id: String,
    kind: String,
    bytes: Vec<u8>,
}

fn batch_error(reason: String) -> Error {
    Error::GitOutput { command: "cat-file --batch".to_owned(), reason }
}

/// Parses `cat-file --batch` output: per request either `<spec> missing\n` or
/// `<object> <type> <size>\n<content>\n`. The size header delimits the content, so files
/// containing newlines or any other bytes parse correctly. Fails when the output does not hold
/// exactly `count` well-formed records.
fn parse_batch(output: &[u8], count: usize) -> Result<Vec<Option<BatchObject>>, Error> {
    let mut objects = Vec::with_capacity(count);
    let mut at = 0;
    for _ in 0..count {
        let rest = output.get(at..).unwrap_or_default();
        let header_len = rest.iter().position(|b| *b == b'\n').ok_or_else(|| batch_error("truncated output".into()))?;
        let header = std::str::from_utf8(&rest[..header_len]).map_err(|_| batch_error("header is not text".into()))?;
        at += header_len + 1;
        if header.ends_with(" missing") {
            objects.push(None);
            continue;
        }
        let mut fields = header.split(' ');
        let (Some(id), Some(kind), Some(size), None) = (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(batch_error(format!("unexpected header {header:?}")));
        };
        let size = size.parse::<usize>().map_err(|_| batch_error(format!("unexpected header {header:?}")))?;
        let end = at.checked_add(size).ok_or_else(|| batch_error("size overflows".into()))?;
        if output.get(end) != Some(&b'\n') {
            return Err(batch_error(format!("content of {id} is not {size} bytes")));
        }
        objects.push(Some(BatchObject { id: id.to_owned(), kind: kind.to_owned(), bytes: output[at..end].to_vec() }));
        at = end + 1;
    }
    if at != output.len() {
        return Err(batch_error("trailing output".into()));
    }
    Ok(objects)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_push_refusal_tells_a_lost_race_from_a_refusal() {
        let verdict = |reference: &str, reason: &str| {
            format!("To remote\n!\t{reference}:{reference}\t[rejected] ({reason})\nDone\n")
        };
        let stale = |text: &str| matches!(push_refusal(text, b""), Error::StalePush { .. });
        for reason in ["stale info", "fetch first", "non-fast-forward"] {
            assert!(stale(&verdict("refs/heads/a", reason)), "{reason}");
        }
        let refused =
            push_refusal("!\t:refs/heads/main\t[remote rejected] (deletion of the current branch prohibited)\n", b"");
        assert!(
            matches!(&refused, Error::PushRejected { reference, reason }
                if reference == "refs/heads/main" && reason == "deletion of the current branch prohibited"),
            "{refused:?}"
        );
        // The other refs of an atomic push are refused too, but only as collateral.
        let collateral =
            format!("{}{}", verdict("refs/cel/layers/x", "atomic push failed"), verdict("refs/heads/a", "stale info"));
        assert!(stale(&collateral));
        let nothing = push_refusal("To remote\nDone\n", b"remote: hook declined\nfatal: https://tok@host/r failed\n");
        assert!(
            matches!(&nothing, Error::PushRejected { reference, reason }
                if reference.is_empty() && reason.contains("hook declined") && !reason.contains("tok@")),
            "{nothing:?}"
        );
    }

    #[test]
    fn test_redact_userinfo_strips_credentials_from_quoted_urls() {
        let table = [
            (
                "fatal: unable to access 'https://tok@host/o/r.git/': failed",
                "fatal: unable to access 'https://host/o/r.git/': failed",
            ),
            ("To ssh://git:pw@host:22/o/r", "To ssh://host:22/o/r"),
            ("fatal: 'git@host:o/r' does not appear", "fatal: 'git@host:o/r' does not appear"),
            ("no urls here\n", "no urls here\n"),
        ];
        for (input, expected) in table {
            assert_eq!(redact_userinfo(input), expected, "{input:?}");
        }
    }

    #[test]
    fn test_tree_hash_accepts_only_lowercase_hex_of_a_hash_length() {
        let cases = [
            ("a".repeat(40), true),
            ("0".repeat(64), true),
            ("a".repeat(39), false),
            ("A".repeat(40), false),
            ("g".repeat(40), false),
            (String::new(), false),
        ];
        for (input, valid) in cases {
            assert_eq!(input.parse::<TreeHash>().is_ok(), valid, "{input:?}");
        }
    }

    #[test]
    fn test_parse_refs_keeps_readable_refs_and_reports_non_utf8_names() {
        let oid = "1".repeat(40);
        let mut output = format!("refs/heads/main\0{oid}\nrefs/remotes/origin/HEAD\0{oid}\n").into_bytes();
        output.extend_from_slice(b"refs/heads/bad\xff\0");
        output.extend_from_slice(format!("{oid}\nrefs/remotes/origin/x\0{oid}\n").as_bytes());
        let listing = parse_refs(&output, "for-each-ref").expect("parse");

        let found: Vec<_> = listing.branches.iter().map(|b| (b.name.as_str(), b.is_remote)).collect();
        assert_eq!(found, [("main", false), ("origin/x", true)]);
        assert_eq!(listing.unreadable, ["refs/heads/bad\u{fffd}"]);
        assert!(matches!(parse_refs(b"no-separator\n", "for-each-ref"), Err(Error::GitOutput { .. })));
        assert!(matches!(parse_refs(b"refs/tags/t\0abc\n", "for-each-ref"), Err(Error::GitOutput { .. })));
    }

    #[test]
    fn test_read_cel_over_the_output_cap_is_the_runners_cap_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .expect("git runs");
            assert!(output.status.success(), "git {args:?}");
            String::from_utf8(output.stdout).expect("utf8").trim().to_owned()
        };
        git(&["init", "-q"]);
        std::fs::create_dir(dir.path().join(".cel")).expect("mkdir");
        std::fs::write(dir.path().join(".cel/a.txt"), "x").expect("write");
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "c"]);
        let tree: TreeHash = git(&["rev-parse", "HEAD:.cel"]).parse().expect("tree hash");

        let strict = GitConfig { max_output_bytes: 8, ..GitConfig::default() };
        let cache = ReadCache { capacity: 1, entries: HashMap::new(), order: VecDeque::new() };
        let repo = GitRepo {
            inner: Arc::new(RepoInner {
                toplevel: dir.path().to_path_buf(),
                git: strict.clone(),
                fetch_git: strict,
                ssh_keys: None,
                cancel: CancelFlag::new(),
                cache: Mutex::new(cache),
                uncached_reads: AtomicU64::new(0),
            }),
            limits: ModelLimits::default(),
        };
        let err = repo.read_cel(&tree).expect_err("over the cap");
        assert!(matches!(err, Error::Extract(cel_extract::Error::GitOutputTooLarge { .. })), "{err:?}");
    }

    #[test]
    fn test_parse_batch_uses_length_headers_and_reports_missing() {
        let (x, y) = ("x".repeat(40), "y".repeat(40));
        let mut output = format!("{x} blob 7\nline1\n\n\n").into_bytes();
        output.extend_from_slice(format!("{y} blob 0\n\nHEAD:a file missing\n").as_bytes());
        let objects = parse_batch(&output, 3).expect("parse");
        assert_eq!(
            objects[0].as_ref().map(|o| (o.id.as_str(), o.kind.as_str(), o.bytes.as_slice())),
            Some((x.as_str(), "blob", &b"line1\n\n"[..]))
        );
        assert_eq!(objects[1].as_ref().map(|o| o.bytes.len()), Some(0));
        assert!(objects[2].is_none());
    }

    #[test]
    fn test_parse_batch_rejects_damaged_output() {
        let object = "x".repeat(40);
        let cases = [
            format!("{object} blob 9\nshort\n"),
            format!("{object} blob 1\nz\nextra"),
            format!("{object} blob\n"),
            format!("{object} blob many\n"),
            String::new(),
        ];
        for output in cases {
            assert!(matches!(parse_batch(output.as_bytes(), 1), Err(Error::GitOutput { .. })), "{output:?}");
        }
    }

    #[test]
    fn test_parse_listing_reports_every_mode_and_read_cel_refusal_is_by_mode() {
        let listing = format!(
            "100644 blob {}\tnodes/a.json\0100755 blob {}\tb\0120000 blob {}\tlink\0160000 commit {}\tsub\0",
            "1".repeat(40),
            "2".repeat(40),
            "3".repeat(40),
            "4".repeat(40)
        );
        let mut raw = listing.into_bytes();
        raw.extend_from_slice(format!("100644 blob {}\tbad", "5".repeat(40)).as_bytes());
        raw.extend_from_slice(b"\xff\0");
        let TreeListing { entries, unreadable } = parse_listing(&raw).expect("ok");
        assert_eq!(unreadable, [b"bad\xff".to_vec()], "one bad path does not fail the listing");
        let regular: Vec<_> = entries.iter().map(|e| (e.path.as_str(), e.is_regular_file())).collect();
        assert_eq!(regular, [("nodes/a.json", true), ("b", true), ("link", false), ("sub", false)]);
    }

    #[test]
    fn test_check_repo_path_table() {
        for (path, ok) in [
            ("a/b.ts", true),
            ("a..b/c", true),
            (".cel/x", true),
            ("", false),
            ("/etc/passwd", false),
            ("../x", false),
            ("a/../b", false),
            ("a/..", false),
            ("a\0b", false),
            ("a\nb", false),
            ("a\rb", true),
            (":(top)a", false),
            (":!a", false),
            ("a:b", true),
            ("a/", false),
            ("a//b.ts", false),
            ("./a", false),
            ("a/./b", false),
            (".", false),
        ] {
            assert_eq!(check_repo_path(path).is_ok(), ok, "{path:?}");
        }
    }
}
