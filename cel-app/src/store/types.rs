//! The vocabulary of model stores. Every type validates on construction and parses from and
//! prints to its string form, so a value that exists is a value that passed its checks.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use cel_core::{Entropy, Ref};
use xxhash_rust::xxh3::xxh3_128;

use super::layers::validate_layer_name;
use crate::error::Error;
use crate::repo::{TreeHash, check_repo_path};

/// The files of a `.cel/` model keyed by repo-relative path (`.cel/...`) with `/`
/// separators; contents are UTF-8 text.
pub type CelFiles = BTreeMap<String, String>;

const LINEAGE_HEX_LEN: usize = 32;
const LOCK_ID_HEX_LEN: usize = 32;
const LINEAGE_BYTES: usize = LINEAGE_HEX_LEN / 2;
/// Longest accepted content id or revision: a 64-digit git object id with room to spare.
const MAX_TOKEN_LEN: usize = 128;

fn invalid_value(kind: &'static str, value: &str, reason: &'static str) -> Error {
    Error::InvalidStoreValue { kind, value: value.to_owned(), reason }
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The stable id of a store implementation, as written in a store spec.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BackendId(&'static str);

impl BackendId {
    /// The model lives in the project's own `.cel/`.
    pub const IN_REPO: BackendId = BackendId("in-repo");
    /// The model lives in a directory outside the project.
    pub const LOCAL_DIR: BackendId = BackendId("local-dir");
    /// The model lives on hidden refs of the project's own repository.
    pub const HIDDEN_REFS: BackendId = BackendId("hidden-refs");
    /// The model lives in a separate git repository.
    pub const SIDECAR: BackendId = BackendId("sidecar");
    /// The model lives in an S3-compatible bucket.
    pub const OBJECT_STORE: BackendId = BackendId("object-store");

    /// An id for a backend that is not built in (a test double, a plugin).
    pub const fn new(id: &'static str) -> Self {
        Self(id)
    }

    pub fn as_str(&self) -> &'static str {
        self.0
    }
}

impl fmt::Display for BackendId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// `<backend>:<location>`, split at the first `:`; a bare backend id has an empty location.
/// Never holds a password: secrets are not configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreSpec {
    backend: String,
    location: String,
}

impl StoreSpec {
    pub fn new(backend: &str, location: &str) -> Result<Self, Error> {
        let spec = if location.is_empty() { backend.to_owned() } else { format!("{backend}:{location}") };
        spec.parse()
    }

    pub fn backend(&self) -> &str {
        &self.backend
    }

    /// Untrusted text: escape it before showing it anywhere and shorten it with
    /// `display_location`.
    pub fn location(&self) -> &str {
        &self.location
    }

    /// The spec as it was written, URL userinfo (a user name, never a password) included: for
    /// writing back to a config file, never for showing.
    pub fn written(&self) -> String {
        if self.location.is_empty() { self.backend.clone() } else { format!("{}:{}", self.backend, self.location) }
    }
}

/// True when the location is a URL whose userinfo carries a password (`scheme://user:pass@host`).
pub(crate) fn has_url_password(location: &str) -> bool {
    let Some((_, rest)) = location.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    authority.rsplit_once('@').is_some_and(|(userinfo, _)| userinfo.contains(':'))
}

/// `location` without the userinfo of a URL, which names an account and must not be echoed.
pub(crate) fn strip_userinfo(location: &str) -> String {
    let Some((scheme, rest)) = location.split_once("://") else {
        return location.to_owned();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    format!("{scheme}://{host}{tail}")
}

impl FromStr for StoreSpec {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        let echoed = input.split_once('?').map_or(input, |(head, _)| head);
        let invalid = |reason: &'static str| Error::InvalidStoreSpec { input: strip_userinfo(echoed), reason };
        if input.chars().any(char::is_control) {
            return Err(invalid("must not contain control characters"));
        }
        let (backend, location) = input.split_once(':').unwrap_or((input, ""));
        if backend.is_empty() {
            return Err(invalid("the backend id before ':' is empty"));
        }
        if !backend.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
            return Err(invalid("the backend id may only use a-z, 0-9 and '-'"));
        }
        if has_url_password(location) {
            return Err(Error::SecretInLocation);
        }
        Ok(Self { backend: backend.to_owned(), location: location.to_owned() })
    }
}

impl fmt::Display for StoreSpec {
    /// The spec with URL userinfo removed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.location.is_empty() {
            f.write_str(&self.backend)
        } else {
            write!(f, "{}:{}", self.backend, strip_userinfo(&self.location))
        }
    }
}

/// A project branch whose model a store keeps. Follows the layer-name rules, which are stricter
/// than git's, so the name is safe in refs, file names and URLs.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BranchName(String);

impl BranchName {
    pub fn new(name: &str) -> Result<Self, Error> {
        match validate_layer_name(name) {
            Ok(()) => Ok(Self(name.to_owned())),
            Err(Error::InvalidLayerName { name, reason }) => Err(Error::InvalidBranch { name, reason }),
            Err(other) => Err(other),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for BranchName {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        Self::new(input)
    }
}

impl fmt::Display for BranchName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn check_token(kind: &'static str, value: &str) -> Result<(), Error> {
    if value.is_empty() || value.len() > MAX_TOKEN_LEN {
        return Err(invalid_value(kind, value, "must be 1 to 128 characters"));
    }
    if !value.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        return Err(invalid_value(kind, value, "only letters, digits, '.', '_' and '-' are allowed"));
    }
    Ok(())
}

/// Identity of a model's content: a `.cel` tree hash for git-backed reads, otherwise the
/// xxh3-128 of the file map. Equal ids mean equal files.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ContentId(String);

impl ContentId {
    /// Hashes every path and content, each prefixed by its length so no two file maps collide by
    /// concatenation.
    pub fn of_files(files: &CelFiles) -> Self {
        let mut bytes = Vec::new();
        for (path, text) in files {
            for part in [path, text] {
                bytes.extend_from_slice(&(part.len() as u64).to_le_bytes());
                bytes.extend_from_slice(part.as_bytes());
            }
        }
        Self(to_hex(&xxh3_128(&bytes).to_be_bytes()))
    }

    pub fn of_tree(tree: &TreeHash) -> Self {
        Self(tree.as_str().to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ContentId {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        check_token("content id", input)?;
        Ok(Self(input.to_owned()))
    }
}

impl fmt::Display for ContentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An opaque token naming one stored version of a branch's model, used as the compare-and-swap
/// guard of a write. Only the store that issued it can interpret it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Revision(String);

impl Revision {
    /// The revision of a store that versions by content.
    pub fn of_content(content: &ContentId) -> Self {
        Self(content.0.clone())
    }

    /// The revision of a store that counts versions.
    pub fn of_version(version: u64) -> Self {
        Self(format!("s{version}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Revision {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        check_token("revision", input)?;
        Ok(Self(input.to_owned()))
    }
}

impl fmt::Display for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Names one model's history across stores: 32 lowercase hex digits drawn once, when the model
/// is first created. Two stores holding different lineages never share history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lineage(String);

impl Lineage {
    pub fn from_entropy(entropy: &mut (impl Entropy + ?Sized)) -> Result<Self, cel_core::Error> {
        let mut bytes = [0u8; LINEAGE_BYTES];
        entropy.fill(&mut bytes)?;
        Ok(Self(to_hex(&bytes)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Lineage {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        if input.len() != LINEAGE_HEX_LEN || !input.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
            return Err(invalid_value("lineage", input, "must be 32 lowercase hex digits"));
        }
        Ok(Self(input.to_owned()))
    }
}

impl fmt::Display for Lineage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How many times a model was saved in its lineage, counting from 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Serial(u64);

impl Serial {
    pub const FIRST: Serial = Serial(1);

    pub fn new(value: u64) -> Result<Self, Error> {
        if value == 0 {
            return Err(invalid_value("serial", "0", "serials start at 1"));
        }
        Ok(Self(value))
    }

    pub fn next(self) -> Result<Self, Error> {
        let next = self.0.checked_add(1).ok_or_else(|| invalid_value("serial", &self.0.to_string(), "overflows"))?;
        Ok(Self(next))
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for Serial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Prefix of the identity of a project known only by its path; a hash of the path follows.
const PATH_IDENTITY_PREFIX: &str = "path:";

/// Hex digits in the path hash of a `path:` identity: an xxh3-128 digest.
const PATH_HASH_HEX_LEN: usize = 32;

/// Which project a model describes, independent of where the project is cloned: the normalised
/// origin URL (`host/owner/repo`, lowercase host, no scheme, userinfo, `.git` or trailing slash),
/// or, when the project has no usable origin, `path:` and a hash of its absolute path. The path
/// itself names the user's home directory and is never stored in a model that may be shared.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProjectIdentity(String);

impl ProjectIdentity {
    /// Normalises `https://u@Host/o/r.git/`, `ssh://git@host:22/o/r` and the scp form
    /// `git@host:o/r.git`. Fails with `InvalidStoreValue` for anything else, such as a local path.
    pub fn from_remote_url(url: &str) -> Result<Self, Error> {
        let invalid = |reason| invalid_value("project identity", &strip_userinfo(url), reason);
        let url = url.trim();
        let rest = match url.split_once("://") {
            Some((_, rest)) => rest.to_owned(),
            None => match url.split_once(':') {
                Some((host, path)) if !host.contains('/') => format!("{host}/{path}"),
                _ => return Err(invalid("not a URL or an scp-style address")),
            },
        };
        let (authority, path) = rest.split_once('/').unwrap_or((rest.as_str(), ""));
        let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host).to_ascii_lowercase();
        // The port names a transport, not a project: `ssh://host:22/o/r` and `host:o/r` are one project.
        let host = if host.starts_with('[') { host } else { host.split(':').next().unwrap_or("").to_owned() };
        let path = path.split(['?', '#']).next().unwrap_or("").trim_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path).trim_end_matches('/');
        if host.is_empty() || path.is_empty() {
            return Err(invalid("needs a host and a path"));
        }
        Self::from_normalised(&format!("{host}/{path}"))
    }

    /// Normalises the key of a `stores.toml` entry: a remote URL, an scp-style address, a bare
    /// `host/owner/repo`, an absolute path (without a trailing `/`), or a `path:<hash>` identity as
    /// `cel backend set` writes it for a project without a usable origin. A `path:` key whose hash
    /// is not 32 lowercase hex digits fails with `InvalidStoreValue` rather than being read as an
    /// scp address of a host named `path`.
    pub fn from_config_key(key: &str) -> Result<Self, Error> {
        let key = key.trim();
        if let Some(hash) = key.strip_prefix(PATH_IDENTITY_PREFIX) {
            let is_hash =
                hash.len() == PATH_HASH_HEX_LEN && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            if !is_hash {
                return Err(invalid_value("project identity", key, "a path: key needs 32 lowercase hex digits"));
            }
            return Ok(Self(key.to_owned()));
        }
        if key.starts_with('/') {
            return Self::from_path(Path::new(key.trim_end_matches('/')));
        }
        if key.contains(':') {
            return Self::from_remote_url(key);
        }
        Self::from_remote_url(&format!("ssh://{key}"))
    }

    /// The identity of a project at `toplevel` (already canonical) whose `origin` is `origin_url`.
    /// An origin that is not a URL (a local path) identifies nothing portable, so the path is used.
    pub fn of_project(origin_url: Option<&str>, toplevel: &Path) -> Result<Self, Error> {
        match origin_url.map(Self::from_remote_url) {
            Some(Ok(identity)) => Ok(identity),
            Some(Err(_)) | None => Self::from_path(toplevel),
        }
    }

    /// The identity of a project known only by where it is on this machine.
    pub fn from_path(path: &Path) -> Result<Self, Error> {
        let text = path.display().to_string();
        if text.is_empty() || text.chars().any(char::is_control) {
            return Err(invalid_value("project identity", &text, "must be a path without control characters"));
        }
        Ok(Self(format!("{PATH_IDENTITY_PREFIX}{}", to_hex(&xxh3_128(text.as_bytes()).to_be_bytes()))))
    }

    fn from_normalised(value: &str) -> Result<Self, Error> {
        if value.is_empty() || value.chars().any(char::is_control) {
            return Err(invalid_value("project identity", value, "must be non-empty text without control characters"));
        }
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ProjectIdentity {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        Self::from_normalised(input)
    }
}

impl fmt::Display for ProjectIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The project commit a stored model was last brought up to date with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Describes {
    pub project: ProjectIdentity,
    commit: String,
}

impl Describes {
    /// `commit` must be a full git object id: 40 or 64 lowercase hex digits.
    pub fn new(project: ProjectIdentity, commit: &str) -> Result<Self, Error> {
        let hex = matches!(commit.len(), 40 | 64) && commit.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'));
        if !hex {
            return Err(invalid_value("commit", commit, "must be 40 or 64 lowercase hex digits"));
        }
        Ok(Self { project, commit: commit.to_owned() })
    }

    pub fn commit(&self) -> &str {
        &self.commit
    }
}

/// What a store records about a model besides its files, for stores that keep it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateMeta {
    pub lineage: Lineage,
    pub serial: Serial,
    pub describes: Option<Describes>,
}

/// One stored version of a branch's model.
#[derive(Clone, Debug)]
pub struct StoredModel {
    pub files: Arc<CelFiles>,
    pub content: ContentId,
    pub revision: Revision,
    /// `None` for a store that keeps no metadata, and for a model stored without any.
    pub meta: Option<StateMeta>,
}

/// Which stored model to read.
#[derive(Clone, Copy, Debug)]
pub enum ModelAt<'a> {
    /// What this project branch's working copy holds right now.
    Working { branch: &'a BranchName },
    /// The current model of a branch in the store, whatever the project's checkout is.
    Branch(&'a BranchName),
    /// One stored version of a branch, named by a revision this store issued for it; `None` when
    /// that version is no longer kept (or never was). Only stores that version their models
    /// support it, so a merge can find the base a copy started from.
    Revision { branch: &'a BranchName, rev: &'a Revision },
    /// A project git revision (`HEAD~2`, a tag, a commit): the in-repo store only, because only
    /// there the model is versioned with the code. Every other store refuses it with
    /// `UnsupportedModelAt`.
    ProjectRev(&'a str),
}

/// The state a write expects to find, which is what makes a write a compare-and-swap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expected {
    /// No model is stored for the branch yet.
    Absent,
    /// The stored model is at exactly this revision.
    At(Revision),
}

/// One save of a branch's whole model.
#[derive(Clone, Copy, Debug)]
pub struct WriteRequest<'a> {
    pub branch: &'a BranchName,
    pub files: &'a CelFiles,
    pub meta: Option<&'a StateMeta>,
    pub expected: &'a Expected,
    /// The version of a remote's model this one merges in. A store that keeps history records it
    /// as a second parent, so the remote's history stays reachable from the local one; the others
    /// ignore it.
    pub merged_from: Option<&'a Revision>,
    /// Milliseconds since the Unix epoch, from the caller's clock: stores read no clock.
    pub when_ms: u64,
}

/// How a store keeps writers apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockMode {
    /// The store's own compare-and-swap is the lock: a write that lost the race fails, so there
    /// is never a lock to hold, show or clear.
    Atomic,
    /// A lock object with an owner and an expiry, taken before the work and released after it.
    Explicit,
}

/// Names one explicit lock: 32 lowercase hex digits drawn when the lock is taken, so a holder
/// releases only its own lock and `force-unlock` names the one to clear.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockId(String);

impl LockId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for LockId {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        if input.len() != LOCK_ID_HEX_LEN || !input.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
            return Err(invalid_value("lock id", input, "must be 32 lowercase hex digits"));
        }
        Ok(Self(input.to_owned()))
    }
}

impl fmt::Display for LockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a lock holder is doing, shown to anyone who finds the lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockOperation {
    Pull,
    Push,
}

impl FromStr for LockOperation {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        match input {
            "pull" => Ok(Self::Pull),
            "push" => Ok(Self::Push),
            _ => Err(invalid_value("lock operation", input, "must be pull or push")),
        }
    }
}

impl fmt::Display for LockOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Pull => "pull",
            Self::Push => "push",
        })
    }
}

/// What a remote's lock object carries to tell one holding of it from the next, like an etag: it
/// changes whenever the lock is taken or taken over. Opaque; only the remote interprets it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockVersion(String);

impl LockVersion {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for LockVersion {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        check_token("lock version", input)?;
        Ok(Self(input.to_owned()))
    }
}

impl fmt::Display for LockVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A lock a remote holds on one branch's model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockInfo {
    pub id: LockId,
    pub branch: BranchName,
    /// Who took it. Untrusted text on a shared remote: escape it before showing it.
    pub owner: String,
    pub operation: LockOperation,
    pub created_ms: u64,
    pub expires_ms: u64,
    /// Taking over an expired lock and releasing a lock are conditional on this: they act only on
    /// the lock that still carries the version the caller saw.
    pub version: LockVersion,
}

/// A request to take the lock on `branch`: held until `now_ms + ttl` unless released first.
#[derive(Clone, Copy, Debug)]
pub struct LockRequest<'a> {
    pub id: &'a LockId,
    pub branch: &'a BranchName,
    pub owner: &'a str,
    pub operation: LockOperation,
    pub now_ms: u64,
    pub ttl: Duration,
}

/// What a branch's model looked like when it last matched the remote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pulled {
    /// The remote's own name for that version: the guard of the next push.
    pub revision: Revision,
    /// Its content, so "changed since" needs no read of a version the remote may have pruned.
    pub content: ContentId,
    pub serial: Serial,
}

/// How an element or file was changed by one side of a conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictChange {
    Added,
    Modified,
    Removed,
}

impl FromStr for ConflictChange {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        match input {
            "added" => Ok(Self::Added),
            "modified" => Ok(Self::Modified),
            "removed" => Ok(Self::Removed),
            _ => Err(invalid_value("conflict change", input, "must be added, modified or removed")),
        }
    }
}

impl fmt::Display for ConflictChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Added => "added",
            Self::Modified => "modified",
            Self::Removed => "removed",
        })
    }
}

/// What a conflict is about: one element of the model, or one of its document files.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConflictTarget {
    Element(Ref),
    /// A repository-relative path (`check_repo_path` holds for it).
    File(String),
}

const FILE_TARGET_PREFIX: &str = "file:";

impl FromStr for ConflictTarget {
    type Err = Error;

    /// `node:<id>`, `edge:<id>`, `machine:<id>` or `file:<path>`.
    fn from_str(input: &str) -> Result<Self, Error> {
        match input.strip_prefix(FILE_TARGET_PREFIX) {
            Some(path) => {
                check_repo_path(path)?;
                Ok(Self::File(path.to_owned()))
            }
            None => Ok(Self::Element(input.parse()?)),
        }
    }
}

impl fmt::Display for ConflictTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Element(reference) => reference.fmt(f),
            Self::File(path) => write!(f, "{FILE_TARGET_PREFIX}{path}"),
        }
    }
}

/// One thing both sides changed differently since they last agreed. The merged model kept the
/// local side's value until the conflict is resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElementConflict {
    pub target: ConflictTarget,
    pub ours: ConflictChange,
    pub theirs: ConflictChange,
}

/// What a store with a remote keeps beside each branch's model, locally and never shared.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkingState {
    /// The version the model last matched; `None` before the first pull or push.
    pub pulled: Option<Pulled>,
    /// Conflicts a pull found, until they are resolved. A push is refused while there are any.
    pub conflicts: Vec<ElementConflict>,
    /// The model was deleted here while the remote still has it: the next fetch must not bring it
    /// back, and the next push deletes the remote's copy.
    pub tombstone: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_store_spec_parses_and_rejects() {
        let ok = [
            ("in-repo", "in-repo", ""),
            ("local-dir:/srv/models", "local-dir", "/srv/models"),
            ("sidecar:git@h:o/r.git", "sidecar", "git@h:o/r.git"),
            ("sidecar:https://user@h/r", "sidecar", "https://user@h/r"),
        ];
        for (input, backend, location) in ok {
            let spec: StoreSpec = input.parse().unwrap();
            assert_eq!((spec.backend(), spec.location()), (backend, location), "{input}");
        }
        let bad = [
            ("", "empty backend"),
            (":/x", "empty backend"),
            ("Local:/x", "uppercase backend"),
            ("local dir:/x", "space in backend"),
            ("local-dir:/x\n", "control character"),
        ];
        for (input, why) in bad {
            assert!(matches!(input.parse::<StoreSpec>(), Err(Error::InvalidStoreSpec { .. })), "{why}");
        }
        for secret in ["sidecar:https://u:pw@h/r", "sidecar:ssh://git:hunter2@h:22/r"] {
            assert!(matches!(secret.parse::<StoreSpec>(), Err(Error::SecretInLocation)), "{secret}");
        }
    }

    #[test]
    fn test_store_spec_errors_never_echo_the_query() {
        let table =
            ["Bad:s3://b?endpoint=https://hunter2.example.com", "bad name:s3://b/p?token=hunter2", "x\n?k=hunter2"];
        for input in table {
            let text = input.parse::<StoreSpec>().unwrap_err().to_string();
            assert!(!text.contains("hunter2"), "{text}");
        }
    }

    #[test]
    fn test_store_spec_display_drops_userinfo() {
        let table = [
            ("sidecar:https://user@h/r", "sidecar:https://h/r"),
            ("sidecar:git@h:o/r.git", "sidecar:git@h:o/r.git"),
            ("local-dir:/srv/m", "local-dir:/srv/m"),
            ("in-repo", "in-repo"),
        ];
        for (input, shown) in table {
            assert_eq!(input.parse::<StoreSpec>().unwrap().to_string(), shown);
        }
    }

    #[test]
    fn test_branch_name_accepts_layer_names_only() {
        for ok in ["main", "feature/x-1", "a.b_c"] {
            assert_eq!(BranchName::new(ok).unwrap().as_str(), ok);
        }
        for bad in ["", "-x", "a..b", "a//b", "/a", "a b", "a.lock", ".hidden", "a/.b", "a%2Fb"] {
            assert!(matches!(BranchName::new(bad), Err(Error::InvalidBranch { .. })), "{bad:?}");
        }
    }

    #[test]
    fn test_lineage_parses_hex_only() {
        let good = "0123456789abcdef0123456789abcdef";
        assert_eq!(good.parse::<Lineage>().unwrap().as_str(), good);
        for bad in ["", "0123", "0123456789ABCDEF0123456789ABCDEF", "g123456789abcdef0123456789abcdef"] {
            assert!(matches!(bad.parse::<Lineage>(), Err(Error::InvalidStoreValue { .. })), "{bad:?}");
        }
    }

    #[test]
    fn test_lineage_from_entropy_uses_every_byte() {
        struct Fixed;
        impl Entropy for Fixed {
            fn fill(&mut self, buf: &mut [u8]) -> Result<(), cel_core::Error> {
                buf.fill(0xab);
                Ok(())
            }
        }
        assert_eq!(Lineage::from_entropy(&mut Fixed).expect("lineage").as_str(), "ab".repeat(16));
    }

    #[test]
    fn test_serial_starts_at_one_and_counts() {
        assert!(Serial::new(0).is_err());
        assert_eq!(Serial::FIRST.next().unwrap().get(), 2);
        assert!(Serial::new(u64::MAX).unwrap().next().is_err());
    }

    #[test]
    fn test_project_identity_normalises() {
        let table = [
            ("https://github.com/Owner/Repo.git", "github.com/Owner/Repo"),
            ("https://GitHub.com/o/r/", "github.com/o/r"),
            ("https://user:tok@github.com/o/r.git", "github.com/o/r"),
            ("ssh://git@github.com:22/o/r.git", "github.com/o/r"),
            ("https://host:8443/o/r", "host/o/r"),
            ("git@GitHub.com:o/r.git", "github.com/o/r"),
            ("git@github.com:o/r", "github.com/o/r"),
            ("https://host/o/r.git/", "host/o/r"),
            ("https://host/o/r?x=1#f", "host/o/r"),
        ];
        for (input, want) in table {
            assert_eq!(ProjectIdentity::from_remote_url(input).unwrap().as_str(), want, "{input}");
        }
        for bad in ["", "/srv/git/r.git", "https://host", "https:///o/r", "git@host:"] {
            assert!(ProjectIdentity::from_remote_url(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn test_project_identity_normalises_config_keys() {
        let hash = "0123456789abcdef0123456789abcdef";
        let path_key = format!("path:{hash}");
        let table = [
            ("github.com/o/r", "github.com/o/r"),
            ("GitHub.com/o/r.git/", "github.com/o/r"),
            ("https://GitHub.com/o/r.git", "github.com/o/r"),
            ("git@GitHub.com:o/r.git", "github.com/o/r"),
            ("ssh://git@github.com:22/o/r", "github.com/o/r"),
            (path_key.as_str(), path_key.as_str()),
            (" path:0123456789abcdef0123456789abcdef ", path_key.as_str()),
        ];
        for (input, want) in table {
            assert_eq!(ProjectIdentity::from_config_key(input).unwrap().as_str(), want, "{input}");
        }
        let path = ProjectIdentity::from_path(Path::new("/home/me/app")).unwrap();
        assert_eq!(ProjectIdentity::from_config_key("/home/me/app/").unwrap(), path);
        assert_eq!(ProjectIdentity::from_config_key("/home/me/app").unwrap(), path);
        let bad_paths = [
            "path:",
            "path:0123456789abcdef",
            "path:0123456789ABCDEF0123456789ABCDEF",
            "path:0123456789abcdef0123456789abcdeg",
            "path:0123456789abcdef0123456789abcdef0",
            "path:/home/me/app",
            "path:owner/repo",
        ];
        for bad in ["", "/", "github.com", "https://host"].into_iter().chain(bad_paths) {
            let result = ProjectIdentity::from_config_key(bad);
            assert!(matches!(result, Err(Error::InvalidStoreValue { .. })), "{bad:?}: {result:?}");
        }
    }

    #[test]
    fn test_project_identity_path_key_round_trips() {
        for path in ["/home/me/code/app", "/srv/app", "/"] {
            let identity = ProjectIdentity::from_path(Path::new(path)).unwrap();
            assert_eq!(ProjectIdentity::from_config_key(identity.as_str()).unwrap(), identity, "{path}");
        }
    }

    #[test]
    fn test_project_identity_falls_back_to_the_path() {
        let path = Path::new("/home/me/code/app");
        let hashed = ProjectIdentity::from_path(path).unwrap();
        assert!(hashed.as_str().starts_with("path:") && !hashed.as_str().contains("home"), "{hashed}");
        for origin in [None, Some("/srv/git/app.git")] {
            assert_eq!(ProjectIdentity::of_project(origin, path).unwrap(), hashed);
        }
        assert_ne!(hashed, ProjectIdentity::from_path(Path::new("/home/me/code/other")).unwrap());
        assert_eq!(ProjectIdentity::of_project(Some("git@h:o/r.git"), path).unwrap().as_str(), "h/o/r");
    }

    #[test]
    fn test_describes_requires_a_full_object_id() {
        let project: ProjectIdentity = "h/o/r".parse().unwrap();
        assert!(Describes::new(project.clone(), &"a".repeat(40)).is_ok());
        assert!(Describes::new(project.clone(), &"a".repeat(64)).is_ok());
        for bad in ["", "abc", &"A".repeat(40), &"a".repeat(41)] {
            assert!(Describes::new(project.clone(), bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn test_content_id_separates_file_boundaries() {
        let one: CelFiles = [("a".to_owned(), "bc".to_owned())].into();
        let other: CelFiles = [("ab".to_owned(), "c".to_owned())].into();
        assert_ne!(ContentId::of_files(&one), ContentId::of_files(&other));
        assert_eq!(ContentId::of_files(&one), ContentId::of_files(&one.clone()));
    }

    #[test]
    fn test_tokens_reject_unsafe_characters() {
        for bad in ["", "a/b", "a b", "a\n", &"a".repeat(129)] {
            assert!(bad.parse::<Revision>().is_err(), "{bad:?}");
            assert!(bad.parse::<ContentId>().is_err(), "{bad:?}");
        }
        assert_eq!(Revision::of_version(7).as_str(), "s7");
    }

    #[test]
    fn test_conflict_target_parses_elements_and_checked_paths_only() {
        let table = [
            ("node:api", true),
            ("edge:e1", true),
            ("machine:flow", true),
            ("file:.cel/guide.md", true),
            ("file:", false),
            ("file:/etc/passwd", false),
            ("file:../x", false),
            ("file::(top)x", false),
            ("file:a\nb", false),
            ("what:x", false),
            ("node:", false),
            ("", false),
        ];
        for (text, ok) in table {
            let parsed = text.parse::<ConflictTarget>();
            assert_eq!(parsed.is_ok(), ok, "{text:?}: {parsed:?}");
            if let Ok(target) = parsed {
                assert_eq!(target.to_string(), text);
            }
        }
    }

    #[test]
    fn test_lock_operation_and_version_parse_their_own_text_only() {
        for operation in [LockOperation::Pull, LockOperation::Push] {
            assert_eq!(operation.to_string().parse::<LockOperation>().unwrap(), operation);
        }
        assert!(matches!("delete".parse::<LockOperation>(), Err(Error::InvalidStoreValue { .. })));
        assert!(matches!("".parse::<LockVersion>(), Err(Error::InvalidStoreValue { .. })));
        assert!(matches!("a b".parse::<LockVersion>(), Err(Error::InvalidStoreValue { .. })));
        assert_eq!("v1".parse::<LockVersion>().unwrap().as_str(), "v1");
    }

    #[test]
    fn test_lock_id_and_conflict_change_parse_their_own_text_only() {
        let id = "0123456789abcdef0123456789abcdef";
        assert_eq!(id.parse::<LockId>().unwrap().to_string(), id);
        for bad in ["", "0123", "0123456789ABCDEF0123456789ABCDEF", "g123456789abcdef0123456789abcdef"] {
            assert!(matches!(bad.parse::<LockId>(), Err(Error::InvalidStoreValue { .. })), "{bad:?}");
        }
        for change in [ConflictChange::Added, ConflictChange::Modified, ConflictChange::Removed] {
            assert_eq!(change.to_string().parse::<ConflictChange>().unwrap(), change);
        }
        assert!(matches!("deleted".parse::<ConflictChange>(), Err(Error::InvalidStoreValue { .. })));
    }
}
