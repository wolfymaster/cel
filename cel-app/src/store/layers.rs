use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, PoisonError, RwLock};

use cel_core::{Change, ChangeKind, Diff, Edge, Element, Id, LifecycleState, Node, Ref, Statechart};
use serde::{Deserialize, Serialize};

use xxhash_rust::xxh3::xxh3_64;

use crate::branches::{LinkedBranch, MAX_BRANCHES};
use crate::error::Error;
use crate::narration::{
    Anchor, Annotation, AnnotationKind, AnnotationSeverity, AnnotationStatus, Description, Narration, NarrationField,
    check_content,
};
use crate::push_layer::{PushedLayer, is_page_link};
use crate::repo::{CelRef, CelRefKind, GitRepo, RefEdit, RefSwap, TreeHash, TreeKind};

/// Longest layer name accepted; names may become file or branch names.
const MAX_LAYER_NAME_LEN: usize = 100;

/// Checks that `name` is usable as a branch-like layer name: 1 to 100 characters of
/// `[A-Za-z0-9._/-]`, starting with a letter or digit, with no `..`, no empty path segment, no
/// segment starting with `.` or ending with `.lock`, and no trailing `/` or `.`.
pub fn validate_layer_name(name: &str) -> Result<(), Error> {
    let invalid = |reason: &str| Err(Error::InvalidLayerName { name: name.to_owned(), reason: reason.to_owned() });
    if name.is_empty() || name.len() > MAX_LAYER_NAME_LEN {
        return invalid(&format!("must be 1 to {MAX_LAYER_NAME_LEN} characters"));
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-')) {
        return invalid("only letters, digits, '.', '_', '/' and '-' are allowed");
    }
    if !name.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return invalid("must start with a letter or digit");
    }
    if name.contains("..") {
        return invalid("must not contain '..'");
    }
    if name.split('/').any(|segment| segment.is_empty() || segment.starts_with('.')) {
        return invalid("segments must be non-empty and must not start with '.'");
    }
    if name.ends_with('.') || name.split('/').any(|segment| segment.ends_with(".lock")) {
        return invalid("must not end with '.', and no segment may end with '.lock'");
    }
    Ok(())
}

/// Where a layer's content comes from, which decides who may edit it and who may delete it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerOrigin {
    /// Mirrors a git branch: the repository watcher owns its changes (so the app refuses edits)
    /// and its life (it retires or prunes the layer when the branch stops being one).
    Branch,
    /// Drafted in the app: only a user edits or removes it, whatever branches come and go.
    Draft,
}

/// A stored layer. `changes` is the structural diff of the layer's branch against the base, not
/// the branch model: the layer then overlays whatever the base is now, the same way a git branch
/// rebased onto a newer main would, and untouched elements always follow main.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerRecord {
    /// Validated by `validate_layer_name`; unique within a store.
    pub name: String,
    pub origin: LayerOrigin,
    pub state: LifecycleState,
    pub changes: Diff,
    /// Markdown implementation spec, or `None` when none was generated or an edit made it stale.
    pub spec: Option<String>,
    /// Content identity of the base `spec` was built against (see `App::base_identity`). The spec
    /// satisfies the `HasSpec` guard only while it equals the app's current base identity, which
    /// survives a restart; meaningless when `spec` is `None`.
    pub spec_base: Option<String>,
    /// Milliseconds since the Unix epoch.
    pub created_at: u64,
    /// Milliseconds since the Unix epoch.
    pub updated_at: u64,
    /// What agents said about the layer. Commentary, not structure: it is writable in every
    /// lifecycle state, and a change to it neither stales the spec nor moves `updated_at`.
    pub narration: Narration,
    /// Where the layer's code is written, sorted, each branch once. Written like the narration.
    pub branches: Vec<LinkedBranch>,
    /// What was last pushed of the layer to the project's repository. Written like the narration.
    pub pushed: Option<PushedLayer>,
    /// Optimistic-lock counter: 0 for a record that has never been stored, and one more after
    /// every successful `LayerStore::put`.
    pub version: u64,
}

/// Where a new branch layer's record starts from when it has none of its own.
#[derive(Clone, Copy, Debug, Default)]
pub struct LayerSeed<'a> {
    /// Layers of this store, tried in order, whose live `Branch` record the new layer continues:
    /// the layers a remote-tracking branch of the same name had, where the user's own progress
    /// on the branch is kept until it is checked out locally.
    pub siblings: &'a [String],
    /// The branch a teammate's fetched record is looked up under (`LayerStore::seed_from_remote`),
    /// tried when no sibling has a record.
    pub fetched_branch: Option<&'a str>,
}

/// What `LayerStore::list` found: the records it could read, and the layers whose record it
/// could not, each with why. One bad record never hides the others; `get` and `put` of a name in
/// `unreadable` keep failing with its error rather than guessing.
#[derive(Debug, Default)]
pub struct LayerListing {
    /// Every readable record, ordered by name.
    pub records: Vec<LayerRecord>,
    /// `(name, error)` for each record that is unsupported, corrupt or has an invalid name.
    pub unreadable: Vec<(String, Error)>,
    /// Layers removed here whose teammate's later work is shown anyway; see `GitLayerStore`.
    pub resurfaced: Vec<String>,
}

/// What `LayerStore::prune_orphans` did.
#[derive(Debug, Default)]
pub struct Pruned {
    /// Layers whose record was deleted.
    pub removed: Vec<String>,
    /// `(name, error)` for records that could not be deleted. A record that moved or vanished
    /// since it was listed is left alone and is not a failure.
    pub failed: Vec<(String, Error)>,
}

/// Storage for layer records. Implementations must make `put` atomic with its version check.
pub trait LayerStore: Send + Sync {
    /// The record named `name`, or `None`.
    fn get(&self, name: &str) -> Result<Option<LayerRecord>, Error>;

    /// Every record, ordered by name, and the ones that could not be read.
    fn list(&self) -> Result<LayerListing, Error>;

    /// Stores `record` and returns it with `version` incremented. The write is based on
    /// `record.version`: it fails with `LayerExists` when the version is 0 and the name is taken,
    /// with `UnknownLayer` when the version is above 0 and the name is not stored, and with
    /// `StaleVersion` when the stored version differs. A rejected write changes nothing.
    fn put(&self, record: LayerRecord) -> Result<LayerRecord, Error>;

    /// Deletes the record named `name` and returns it. Fails with `UnknownLayer` when there is none.
    fn remove(&self, name: &str) -> Result<LayerRecord, Error>;

    /// Deletes the record `seen` names if the stored one still has its version and origin, and
    /// returns it. Fails with `UnknownLayer` when there is none, `StaleVersion` when the stored
    /// version differs and `LayerExists` when the origin does; a refused removal changes nothing.
    /// For a caller that decided from a read and must not delete a write that landed since.
    fn remove_seen(&self, seen: &LayerRecord) -> Result<LayerRecord, Error>;

    /// `remove` for a `Branch` record only: fails with `LayerExists` and removes nothing when the
    /// record is a `Draft`, whichever it was when the caller last looked. For the watcher, which
    /// must never delete a draft that took a branch's name in the meantime.
    fn remove_branch(&self, name: &str) -> Result<LayerRecord, Error>;

    /// Names of the stored `Branch` records that outlive the process: the ones a restarted
    /// watcher must still account for. Empty for a store that forgets on exit.
    fn branch_layers(&self) -> Result<BTreeSet<String>, Error>;

    /// Deletes every stored `Branch` record whose name is not in `keep`. `Draft` records are never
    /// touched. A no-op for a store that forgets on exit.
    fn prune_orphans(&self, keep: &BTreeSet<String>) -> Result<Pruned, Error>;

    /// The record a branch layer starts from when it has none of its own: what a remote copy of
    /// the repository (a teammate's) holds for the branch called `source`, which is not itself a
    /// layer of this store. `None` when there is no such record or the store has no remote copies.
    fn seed_from_remote(&self, source: &str) -> Result<Option<LayerRecord>, Error>;
}

/// A `LayerStore` that keeps everything in process memory.
#[derive(Debug, Default)]
pub struct InMemoryLayerStore {
    records: RwLock<BTreeMap<String, LayerRecord>>,
}

impl InMemoryLayerStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl LayerStore for InMemoryLayerStore {
    fn get(&self, name: &str) -> Result<Option<LayerRecord>, Error> {
        // A poisoned lock only means another thread panicked between whole-record operations, so
        // the map is still consistent.
        let records = self.records.read().unwrap_or_else(PoisonError::into_inner);
        Ok(records.get(name).cloned())
    }

    fn list(&self) -> Result<LayerListing, Error> {
        let records = self.records.read().unwrap_or_else(PoisonError::into_inner);
        Ok(LayerListing { records: records.values().cloned().collect(), ..LayerListing::default() })
    }

    fn put(&self, mut record: LayerRecord) -> Result<LayerRecord, Error> {
        validate_layer_name(&record.name)?;
        let mut records = self.records.write().unwrap_or_else(PoisonError::into_inner);
        match (records.get(&record.name), record.version) {
            (Some(_), 0) => return Err(Error::LayerExists(record.name)),
            (None, 1..) => return Err(Error::UnknownLayer(record.name)),
            (Some(stored), expected) if stored.version != expected => {
                return Err(Error::StaleVersion { name: record.name, expected, actual: stored.version });
            }
            _ => {}
        }
        record.version += 1;
        records.insert(record.name.clone(), record.clone());
        Ok(record)
    }

    fn remove(&self, name: &str) -> Result<LayerRecord, Error> {
        let mut records = self.records.write().unwrap_or_else(PoisonError::into_inner);
        records.remove(name).ok_or_else(|| Error::UnknownLayer(name.to_owned()))
    }

    fn remove_seen(&self, seen: &LayerRecord) -> Result<LayerRecord, Error> {
        let mut records = self.records.write().unwrap_or_else(PoisonError::into_inner);
        match records.get(&seen.name) {
            None => Err(Error::UnknownLayer(seen.name.clone())),
            Some(found) if found.origin != seen.origin => Err(Error::LayerExists(seen.name.clone())),
            Some(found) if found.version != seen.version => {
                Err(Error::StaleVersion { name: seen.name.clone(), expected: seen.version, actual: found.version })
            }
            Some(_) => records.remove(&seen.name).ok_or_else(|| Error::UnknownLayer(seen.name.clone())),
        }
    }

    fn remove_branch(&self, name: &str) -> Result<LayerRecord, Error> {
        let mut records = self.records.write().unwrap_or_else(PoisonError::into_inner);
        match records.get(name) {
            None => Err(Error::UnknownLayer(name.to_owned())),
            Some(found) if found.origin == LayerOrigin::Draft => Err(Error::LayerExists(name.to_owned())),
            Some(_) => records.remove(name).ok_or_else(|| Error::UnknownLayer(name.to_owned())),
        }
    }

    fn branch_layers(&self) -> Result<BTreeSet<String>, Error> {
        Ok(BTreeSet::new())
    }

    fn prune_orphans(&self, _keep: &BTreeSet<String>) -> Result<Pruned, Error> {
        Ok(Pruned::default())
    }

    fn seed_from_remote(&self, _source: &str) -> Result<Option<LayerRecord>, Error> {
        Ok(None)
    }
}

/// `schema` tag of a stored record.
const RECORD_SCHEMA: &str = "cel.layer-record";
/// `version` of a record without narration. Such a record is written exactly as it always was, so
/// a build that predates narration still reads every layer nobody narrated.
const RECORD_VERSION_PLAIN: u64 = 1;
/// `version` of a record with a description or annotations, which an older build refuses as
/// unsupported rather than reading it as a record whose extra fields are corrupt.
const RECORD_VERSION_NARRATED: u64 = 2;
/// `version` of a record with linked branches, with or without narration.
const RECORD_VERSION_LINKED: u64 = 3;
/// Adds what was pushed of the layer. Older readers refuse it, and nothing else uses it.
const RECORD_VERSION_PUSHED: u64 = 4;
pub(super) const RECORD_FILE: &str = "record.json";
pub(super) const SPEC_FILE: &str = "spec.md";
/// The only file of the commit that marks a layer as removed; see `GitLayerStore::remove`.
const TOMBSTONE_FILE: &str = "tombstone";
/// Start of the tombstone file's text; the version of the removed record follows, so a layer
/// created again under the name continues its version numbers instead of reusing them.
const TOMBSTONE_HEADER: &str = "removed\nversion: ";

/// Checks the version contract of `LayerStore::put` for a write based on `expected` against what
/// is stored now.
pub(super) fn check_expected(name: &str, expected: u64, stored: Option<&LayerRecord>) -> Result<(), Error> {
    match (stored, expected) {
        (Some(_), 0) => Err(Error::LayerExists(name.to_owned())),
        (None, 1..) => Err(Error::UnknownLayer(name.to_owned())),
        (Some(stored), expected) if stored.version != expected => {
            Err(Error::StaleVersion { name: name.to_owned(), expected, actual: stored.version })
        }
        _ => Ok(()),
    }
}

/// The stored form of a `LayerRecord`, `record.json` in the layer's commit. Separate from the
/// domain type so the file format can stay readable while the domain type moves; the two meet
/// only in `record_to_json` and `record_from_files`. The spec text is not in here: it is the
/// commit's `spec.md`, which keeps it readable and diffable as Markdown.
///
/// Persisted: every field of `LayerRecord`, including `changes`. A layer loaded from a branch gets
/// its changes recomputed by the watcher, but a layer drafted in the app has its changes nowhere
/// else, and `App` reads them from the store for every diagram, edit and spec.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordV1 {
    schema: String,
    version: u64,
    name: String,
    origin: OriginV1,
    state: LifecycleState,
    spec_base: Option<String>,
    created_at: u64,
    updated_at: u64,
    /// `LayerRecord::version`, the optimistic-lock counter.
    record_version: u64,
    changes: Vec<ChangeV1>,
    /// Only in version 2 records, which are the ones with narration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<DescriptionV1>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    annotations: Vec<AnnotationV1>,
    /// Only in version 3 records.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    branches: Vec<BranchV1>,
    /// Only in version 4 records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pushed: Option<PushedV1>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PushedV1 {
    branch: String,
    link: Option<String>,
    sent: Vec<Vec<ChangeV1>>,
    replaced: Vec<ChangeV1>,
}

fn changes_to_wire(changes: &Diff) -> Vec<ChangeV1> {
    changes.iter().map(|(reference, change)| change_to_wire(reference, change)).collect()
}

/// Fails with `CorruptRecord` for a link the page must not offer: records come from stores others
/// write to.
fn pushed_from_wire(layer: &str, wire: PushedV1) -> Result<PushedLayer, Error> {
    let PushedV1 { branch, link, sent, replaced } = wire;
    if link.as_deref().is_some_and(|link| !is_page_link(link)) {
        return Err(Error::CorruptRecord { layer: layer.to_owned(), reason: "the pushed link is no web page".into() });
    }
    let changes = |wire: Vec<ChangeV1>| wire.into_iter().map(change_from_wire).collect();
    Ok(PushedLayer { branch, link, sent: sent.into_iter().map(changes).collect(), replaced: changes(replaced) })
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BranchV1 {
    codebase: String,
    branch: String,
    commit: String,
    merged: bool,
}

/// Fails with `CorruptRecord` for more branches than a layer takes, one listed twice, or a commit
/// that is not one.
fn branches_from_wire(layer: &str, wire: Vec<BranchV1>) -> Result<Vec<LinkedBranch>, Error> {
    let corrupt = |reason: String| Error::CorruptRecord { layer: layer.to_owned(), reason };
    if wire.len() > MAX_BRANCHES {
        return Err(corrupt(format!("{} branches, over the limit of {MAX_BRANCHES}", wire.len())));
    }
    let mut branches: Vec<LinkedBranch> = Vec::with_capacity(wire.len());
    for BranchV1 { codebase, branch, commit, merged } in wire {
        if commit.parse::<TreeHash>().is_err() {
            return Err(corrupt(format!("branch {branch:?} has no commit id")));
        }
        if branches.iter().any(|known| known.is(&codebase, &branch)) {
            return Err(corrupt(format!("branch {branch:?} of codebase {codebase:?} appears more than once")));
        }
        branches.push(LinkedBranch { codebase, branch, commit, merged });
    }
    branches.sort();
    Ok(branches)
}

/// The two fields every stored record starts with, read first so a record of another schema or
/// version is refused before its other fields are interpreted.
#[derive(Deserialize)]
struct RecordHeader {
    schema: String,
    version: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OriginV1 {
    Branch,
    Draft,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangeV1 {
    #[serde(rename = "ref")]
    target: RefV1,
    kind: ChangeKindV1,
    after: Option<ElementV1>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
enum RefV1 {
    Edge(Id),
    Machine(Id),
    Node(Id),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ChangeKindV1 {
    Added,
    Modified,
    Removed,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
enum ElementV1 {
    Node(Node),
    Edge(Edge),
    Machine(Statechart),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DescriptionV1 {
    text: String,
    author: String,
    updated_at: u64,
    changes_digest: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AnnotationV1 {
    id: Id,
    anchor: AnchorV1,
    kind: KindV1,
    severity: SeverityV1,
    status: StatusV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status_by: Option<String>,
    text: String,
    author: String,
    created_at: u64,
    updated_at: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum KindV1 {
    Gap,
    Risk,
    Question,
    Decision,
    Note,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum SeverityV1 {
    Info,
    Should,
    Must,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum StatusV1 {
    Open,
    Resolved,
    Dismissed,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum AnchorV1 {
    Layer,
    Node { id: Id },
    Edge { id: Id },
}

fn anchor_to_wire(anchor: &Anchor) -> AnchorV1 {
    match anchor {
        Anchor::Layer => AnchorV1::Layer,
        Anchor::Node(id) => AnchorV1::Node { id: id.clone() },
        Anchor::Edge(id) => AnchorV1::Edge { id: id.clone() },
    }
}

fn anchor_from_wire(anchor: AnchorV1) -> Anchor {
    match anchor {
        AnchorV1::Layer => Anchor::Layer,
        AnchorV1::Node { id } => Anchor::Node(id),
        AnchorV1::Edge { id } => Anchor::Edge(id),
    }
}

fn kind_to_wire(kind: AnnotationKind) -> KindV1 {
    match kind {
        AnnotationKind::Gap => KindV1::Gap,
        AnnotationKind::Risk => KindV1::Risk,
        AnnotationKind::Question => KindV1::Question,
        AnnotationKind::Decision => KindV1::Decision,
        AnnotationKind::Note => KindV1::Note,
    }
}

fn kind_from_wire(kind: KindV1) -> AnnotationKind {
    match kind {
        KindV1::Gap => AnnotationKind::Gap,
        KindV1::Risk => AnnotationKind::Risk,
        KindV1::Question => AnnotationKind::Question,
        KindV1::Decision => AnnotationKind::Decision,
        KindV1::Note => AnnotationKind::Note,
    }
}

fn severity_to_wire(severity: AnnotationSeverity) -> SeverityV1 {
    match severity {
        AnnotationSeverity::Info => SeverityV1::Info,
        AnnotationSeverity::Should => SeverityV1::Should,
        AnnotationSeverity::Must => SeverityV1::Must,
    }
}

fn severity_from_wire(severity: SeverityV1) -> AnnotationSeverity {
    match severity {
        SeverityV1::Info => AnnotationSeverity::Info,
        SeverityV1::Should => AnnotationSeverity::Should,
        SeverityV1::Must => AnnotationSeverity::Must,
    }
}

fn status_to_wire(status: AnnotationStatus) -> StatusV1 {
    match status {
        AnnotationStatus::Open => StatusV1::Open,
        AnnotationStatus::Resolved => StatusV1::Resolved,
        AnnotationStatus::Dismissed => StatusV1::Dismissed,
    }
}

fn status_from_wire(status: StatusV1) -> AnnotationStatus {
    match status {
        StatusV1::Open => AnnotationStatus::Open,
        StatusV1::Resolved => AnnotationStatus::Resolved,
        StatusV1::Dismissed => AnnotationStatus::Dismissed,
    }
}

fn narration_to_wire(narration: &Narration) -> (Option<DescriptionV1>, Vec<AnnotationV1>) {
    let description = narration.description.as_ref().map(|d| DescriptionV1 {
        text: d.text.clone(),
        author: d.author.clone(),
        updated_at: d.updated_at,
        changes_digest: d.changes_digest.clone(),
    });
    let annotations = narration
        .annotations
        .iter()
        .map(|a| AnnotationV1 {
            id: a.id.clone(),
            anchor: anchor_to_wire(&a.anchor),
            kind: kind_to_wire(a.kind),
            severity: severity_to_wire(a.severity),
            status: status_to_wire(a.status),
            status_by: a.status_by.clone(),
            text: a.text.clone(),
            author: a.author.clone(),
            created_at: a.created_at,
            updated_at: a.updated_at,
        })
        .collect();
    (description, annotations)
}

/// Largest description or annotation text a stored record may hold, in bytes. A record is read
/// from a store anyone may have pushed to, so reading holds it to caps well above what
/// `NarrationLimits` lets an agent write: a layer saved under looser limits still loads, a hostile
/// record cannot make a reader allocate without bound.
const STORED_TEXT_MAX_BYTES: usize = 1 << 20;
/// Most annotations a stored record may hold; see `STORED_TEXT_MAX_BYTES`.
pub(super) const STORED_ANNOTATIONS_MAX: usize = 10_000;
/// Longest author a stored record may name, in characters; see `STORED_TEXT_MAX_BYTES`.
const STORED_AUTHOR_MAX_CHARS: usize = 256;

fn check_stored(field: NarrationField, text: &str, size: usize, limit: usize) -> Result<(), Error> {
    check_content(field, text)?;
    if size > limit {
        return Err(Error::NarrationTextTooLong { field, size, limit });
    }
    Ok(())
}

fn check_stored_text(field: NarrationField, text: &str, author: &str) -> Result<(), Error> {
    check_stored(field, text, text.len(), STORED_TEXT_MAX_BYTES)?;
    check_stored(NarrationField::Author, author, author.chars().count(), STORED_AUTHOR_MAX_CHARS)
}

/// Fails with `CorruptRecord` when the narration breaks the content rules of an agent's own writes
/// (at the stored caps instead of the configured limits), or when two annotations share an id: a
/// later write would not know which one a status change meant.
fn narration_from_wire(
    layer: &str,
    description: Option<DescriptionV1>,
    annotations: Vec<AnnotationV1>,
) -> Result<Narration, Error> {
    let corrupt = |reason: String| Error::CorruptRecord { layer: layer.to_owned(), reason };
    if annotations.len() > STORED_ANNOTATIONS_MAX {
        return Err(corrupt(format!("{} annotations, over the limit of {STORED_ANNOTATIONS_MAX}", annotations.len())));
    }
    if let Some(d) = &description {
        check_stored_text(NarrationField::Description, &d.text, &d.author)
            .map_err(|e| corrupt(format!("description: {e}")))?;
    }
    let mut seen = BTreeSet::new();
    let mut converted = Vec::with_capacity(annotations.len());
    for a in annotations {
        if !seen.insert(a.id.clone()) {
            return Err(corrupt(format!("annotation {} appears more than once", a.id.as_str())));
        }
        check_stored_text(NarrationField::Annotation, &a.text, &a.author)
            .map_err(|e| corrupt(format!("annotation {}: {e}", a.id.as_str())))?;
        if let Some(by) = &a.status_by {
            check_stored(NarrationField::Author, by, by.chars().count(), STORED_AUTHOR_MAX_CHARS)
                .map_err(|e| corrupt(format!("annotation {} status_by: {e}", a.id.as_str())))?;
        }
        converted.push(Annotation {
            id: a.id,
            anchor: anchor_from_wire(a.anchor),
            kind: kind_from_wire(a.kind),
            severity: severity_from_wire(a.severity),
            status: status_from_wire(a.status),
            status_by: a.status_by,
            text: a.text,
            author: a.author,
            created_at: a.created_at,
            updated_at: a.updated_at,
        });
    }
    let description = description.map(|d| Description {
        text: d.text,
        author: d.author,
        updated_at: d.updated_at,
        changes_digest: d.changes_digest,
    });
    Ok(Narration { description, annotations: converted })
}

/// Identifies `changes` by hashing their canonical wire JSON (XXH3-64, fixed by its specification).
/// The digest is the same in every process and build for a given record schema version; a schema
/// change restales descriptions, which is acceptable. A description is stale once the layer's
/// changes digest differently from when it was written. Not a security boundary.
pub(crate) fn changes_digest(changes: &Diff) -> Result<String, Error> {
    let bytes = serde_json::to_vec(&changes_to_wire(changes)).map_err(|e| cel_core::Error::Encode(e.to_string()))?;
    Ok(format!("xxh3:{:016x}", xxh3_64(&bytes)))
}

fn ref_to_wire(reference: &Ref) -> RefV1 {
    match reference {
        Ref::Edge(id) => RefV1::Edge(id.clone()),
        Ref::Machine(id) => RefV1::Machine(id.clone()),
        Ref::Node(id) => RefV1::Node(id.clone()),
    }
}

fn ref_from_wire(reference: RefV1) -> Ref {
    match reference {
        RefV1::Edge(id) => Ref::Edge(id),
        RefV1::Machine(id) => Ref::Machine(id),
        RefV1::Node(id) => Ref::Node(id),
    }
}

fn change_to_wire(reference: &Ref, change: &Change) -> ChangeV1 {
    let kind = match change.kind {
        ChangeKind::Added => ChangeKindV1::Added,
        ChangeKind::Modified => ChangeKindV1::Modified,
        ChangeKind::Removed => ChangeKindV1::Removed,
    };
    let after = change.after.as_ref().map(|element| match element {
        Element::Node(node) => ElementV1::Node(node.clone()),
        Element::Edge(edge) => ElementV1::Edge(edge.clone()),
        Element::Machine(chart) => ElementV1::Machine(chart.clone()),
    });
    ChangeV1 { target: ref_to_wire(reference), kind, after }
}

fn change_from_wire(change: ChangeV1) -> (Ref, Change) {
    let kind = match change.kind {
        ChangeKindV1::Added => ChangeKind::Added,
        ChangeKindV1::Modified => ChangeKind::Modified,
        ChangeKindV1::Removed => ChangeKind::Removed,
    };
    let after = change.after.map(|element| match element {
        ElementV1::Node(node) => Element::Node(node),
        ElementV1::Edge(edge) => Element::Edge(edge),
        ElementV1::Machine(chart) => Element::Machine(chart),
    });
    (ref_from_wire(change.target), Change { kind, after })
}

/// The `record.json` text of `record`, without its spec.
pub(super) fn record_to_json(record: &LayerRecord) -> Result<String, Error> {
    let (description, annotations) = narration_to_wire(&record.narration);
    let wire = RecordV1 {
        schema: RECORD_SCHEMA.to_owned(),
        version: match (&record.pushed, record.branches.is_empty(), record.narration.is_empty()) {
            (Some(_), _, _) => RECORD_VERSION_PUSHED,
            (None, false, _) => RECORD_VERSION_LINKED,
            (None, true, false) => RECORD_VERSION_NARRATED,
            (None, true, true) => RECORD_VERSION_PLAIN,
        },
        name: record.name.clone(),
        origin: match record.origin {
            LayerOrigin::Branch => OriginV1::Branch,
            LayerOrigin::Draft => OriginV1::Draft,
        },
        state: record.state,
        spec_base: record.spec_base.clone(),
        created_at: record.created_at,
        updated_at: record.updated_at,
        record_version: record.version,
        changes: changes_to_wire(&record.changes),
        description,
        annotations,
        branches: record
            .branches
            .iter()
            .cloned()
            .map(|LinkedBranch { codebase, branch, commit, merged }| BranchV1 { codebase, branch, commit, merged })
            .collect(),
        pushed: record.pushed.as_ref().map(|PushedLayer { branch, link, sent, replaced }| PushedV1 {
            branch: branch.clone(),
            link: link.clone(),
            sent: sent.iter().map(changes_to_wire).collect(),
            replaced: changes_to_wire(replaced),
        }),
    };
    let mut text = serde_json::to_string_pretty(&wire)
        .map_err(|e| Error::CorruptRecord { layer: record.name.clone(), reason: e.to_string() })?;
    text.push('\n');
    Ok(text)
}

/// The record layer `layer` stored as `json` and `spec`. Fails with `UnsupportedRecord` for another
/// schema or version, and with `CorruptRecord` for anything else that does not parse, names a
/// different layer, or carries narration in a version 1 record.
pub(super) fn record_from_files(layer: &str, json: &[u8], spec: Option<Vec<u8>>) -> Result<LayerRecord, Error> {
    let corrupt = |reason: String| Error::CorruptRecord { layer: layer.to_owned(), reason };
    let header: RecordHeader = serde_json::from_slice(json).map_err(|e| corrupt(format!("{RECORD_FILE}: {e}")))?;
    if header.schema != RECORD_SCHEMA || !(RECORD_VERSION_PLAIN..=RECORD_VERSION_PUSHED).contains(&header.version) {
        return Err(Error::UnsupportedRecord {
            layer: layer.to_owned(),
            schema: header.schema,
            version: header.version,
        });
    }
    let wire: RecordV1 = serde_json::from_slice(json).map_err(|e| corrupt(format!("{RECORD_FILE}: {e}")))?;
    if wire.name != layer {
        return Err(corrupt(format!("{RECORD_FILE} names layer {:?}", wire.name)));
    }
    let spec = spec.map(String::from_utf8).transpose().map_err(|_| corrupt(format!("{SPEC_FILE} is not UTF-8")))?;
    if wire.version == RECORD_VERSION_PLAIN && (wire.description.is_some() || !wire.annotations.is_empty()) {
        return Err(corrupt(format!("{RECORD_FILE} is version {RECORD_VERSION_PLAIN} but carries narration")));
    }
    if wire.version < RECORD_VERSION_LINKED && !wire.branches.is_empty() {
        return Err(corrupt(format!("{RECORD_FILE} is version {} but carries branches", wire.version)));
    }
    if wire.version != RECORD_VERSION_PUSHED && wire.pushed.is_some() {
        return Err(corrupt(format!("{RECORD_FILE} is version {} but says what was pushed", wire.version)));
    }
    let narration = narration_from_wire(layer, wire.description, wire.annotations)?;
    let branches = branches_from_wire(layer, wire.branches)?;
    let pushed = wire.pushed.map(|pushed| pushed_from_wire(layer, pushed)).transpose()?;
    Ok(LayerRecord {
        name: wire.name,
        origin: match wire.origin {
            OriginV1::Branch => LayerOrigin::Branch,
            OriginV1::Draft => LayerOrigin::Draft,
        },
        state: wire.state,
        changes: wire.changes.into_iter().map(change_from_wire).collect(),
        spec,
        spec_base: wire.spec_base,
        created_at: wire.created_at,
        updated_at: wire.updated_at,
        narration,
        branches,
        pushed,
        version: wire.record_version,
    })
}

/// Writes `record` (and its spec, when it has one) as a commit on top of `parents`: one for an
/// ordinary write, two for the merge of diverged records. Dated by the record's `updated_at`, so
/// the same record and parents always give the same commit.
pub(super) fn write_record_commit(repo: &GitRepo, record: &LayerRecord, parents: &[&str]) -> Result<String, Error> {
    let record_blob = repo.write_blob(record_to_json(record)?.as_bytes())?;
    let mut files = vec![(RECORD_FILE, record_blob)];
    if let Some(spec) = &record.spec {
        files.push((SPEC_FILE, repo.write_blob(spec.as_bytes())?));
    }
    let files: Vec<(&str, TreeKind, &str)> =
        files.iter().map(|(file, blob)| (*file, TreeKind::Blob, blob.as_str())).collect();
    let tree = repo.write_tree(&files)?;
    let message = format!("layer {}: version {}", record.name, record.version);
    repo.write_commit(&tree, parents, record.updated_at, &message)
}

/// What `commit` holds for layer `name`.
fn stored_at(repo: &GitRepo, name: &str, commit: &str) -> Result<Stored, Error> {
    let files = [RECORD_FILE.to_owned(), SPEC_FILE.to_owned(), TOMBSTONE_FILE.to_owned()];
    let mut blobs = repo.read_blobs(commit, &files)?;
    let corrupt = |reason: String| Error::CorruptRecord { layer: name.to_owned(), reason };
    if let Some(text) = blobs.remove(TOMBSTONE_FILE).flatten() {
        let version = std::str::from_utf8(&text)
            .ok()
            .and_then(|text| text.strip_prefix(TOMBSTONE_HEADER))
            .and_then(|rest| rest.trim_end().parse().ok())
            .ok_or_else(|| corrupt(format!("{TOMBSTONE_FILE} does not hold a removed version")))?;
        return Ok(Stored::Removed { version });
    }
    let json = blobs.remove(RECORD_FILE).flatten().ok_or_else(|| corrupt(format!("{RECORD_FILE} is missing")))?;
    Ok(Stored::Live(Box::new(record_from_files(name, &json, blobs.remove(SPEC_FILE).flatten())?)))
}

/// The record layer `name` holds at `commit`; `None` when that commit is a tombstone (the layer
/// was removed there).
pub(super) fn record_at(repo: &GitRepo, name: &str, commit: &str) -> Result<Option<LayerRecord>, Error> {
    Ok(match stored_at(repo, name, commit)? {
        Stored::Live(record) => Some(*record),
        Stored::Removed { .. } => None,
    })
}

/// A `LayerStore` that keeps each layer as a commit in the repository, so layer state survives a
/// restart and can be shared by pushing the hidden refs (a store with a remote pushes them along with its models).
///
/// A layer is the tip of one hidden ref, chosen by the record's `origin`: `refs/cel/layers/<name>`
/// for a `Branch` layer, `refs/cel/drafts/<name>` for a `Draft`. Whether a branch of that name
/// exists is irrelevant, so a draft that shares a name with a branch stays a draft, and only
/// branch records are ever pruned (see `prune_orphans`). A name never has live records in both
/// namespaces: creating one checks the other namespace in the same ref transaction. The commit's
/// tree holds `record.json` (schema `cel.layer-record`, version 1, or 2 when the layer has narration) and, when the layer has one,
/// `spec.md`. Every `put` is a new commit whose parent is the previous one, so the history of a
/// layer is its audit trail and nothing is ever rewritten; commits carry a fixed identity and the
/// record's `updated_at` as their date.
///
/// `remove` is a commit too: a tombstone (a tree with a lone `tombstone` file) on top of the
/// layer's history, recording the version the removed record had. Readers treat a tombstoned name
/// as absent, a fetch of work the tombstone includes cannot bring the layer back, and creating the
/// name again continues the same history and the same version numbers. Fetched work the tombstone
/// does not include (a teammate's later commit) is shown instead and listed in
/// `LayerListing::resurfaced`: the removal was of what the user saw, not of what came after. A
/// draft tombstone that hides a fetched draft stays when a branch layer takes the name, so the
/// draft does not come back when that layer goes.
///
/// Reads prefer the local ref and fall back to the copy fetched from `origin` under
/// `refs/cel/remotes/origin/drafts/`, so a teammate's draft is readable after one fetch and a
/// write to it creates the local ref on top of it. Fetched copies are never mutated. A fetched
/// `Branch` record is not a layer of this store: it seeds the layer of the same branch through
/// `seed_from_remote`, so a branch's lifecycle state follows the branch without a second, editable
/// copy of it appearing.
///
/// `put` and `remove` are compare-and-swap on the ref, so two stores (processes) over one
/// repository cannot overwrite each other: the loser gets the same error `InMemoryLayerStore`
/// gives. Layers whose names cannot coexist as refs (`a` and `a/b`) cannot both be created; the
/// second `put` fails with the git error.
///
/// A record whose schema or version this build does not know is refused (`UnsupportedRecord`)
/// instead of guessed at: `get` and `put` of its name fail, and `list` reports it in `unreadable`.
pub struct GitLayerStore {
    repo: GitRepo,
    /// The remote whose fetched copies of the records this store reads.
    remote: String,
    /// Parsed commits by commit id. A commit never changes, so entries
    /// never go stale; `list` drops those no ref points at any more.
    cache: Mutex<HashMap<String, Stored>>,
}

/// What the commit at the tip of a layer's ref holds.
#[derive(Clone, Debug)]
enum Stored {
    Live(Box<LayerRecord>),
    /// The layer was removed; `version` is the version its record had.
    Removed {
        version: u64,
    },
}

impl Stored {
    fn record(&self) -> Option<&LayerRecord> {
        match self {
            Self::Live(record) => Some(record.as_ref()),
            Self::Removed { .. } => None,
        }
    }

    fn version(&self) -> u64 {
        match self {
            Self::Live(record) => record.version,
            Self::Removed { version } => *version,
        }
    }
}

/// The newest state of a layer name as stored: the ref a read prefers and what it holds.
struct Tip {
    found: CelRef,
    /// Every local ref of the name (at most one per namespace), the ones a write must swap.
    locals: Vec<CelRef>,
    stored: Stored,
    /// A local tombstone is shadowed by teammate work it does not include; `found` is that work.
    resurfaced: bool,
}

impl Tip {
    fn local(&self, kind: CelRefKind) -> Option<&CelRef> {
        self.locals.iter().find(|local| local.kind == kind)
    }
}

/// What `GitLayerStore::refs_by_name` found.
struct NamedRefs {
    by_name: BTreeMap<String, Vec<CelRef>>,
    /// Ref names that are not valid layer names, each with why.
    invalid: Vec<(String, Error)>,
}

fn kind_of(origin: LayerOrigin) -> CelRefKind {
    match origin {
        LayerOrigin::Branch => CelRefKind::Layer,
        LayerOrigin::Draft => CelRefKind::Draft,
    }
}

impl GitLayerStore {
    /// A store whose teammates' records are the ones fetched from `origin`.
    pub fn new(repo: GitRepo) -> Self {
        Self::for_remote(repo, "origin")
    }

    /// A store whose teammates' records are the ones fetched from the remote `remote`.
    pub fn for_remote(repo: GitRepo, remote: &str) -> Self {
        Self { repo, remote: remote.to_owned(), cache: Mutex::new(HashMap::new()) }
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, HashMap<String, Stored>> {
        // Entries are inserted and removed whole, so a poisoned map is still consistent.
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The refs a read of each name sees, in the order reads prefer them (local before fetched,
    /// layers before drafts), plus the ref names that are not valid layer names. Fetched `Branch`
    /// records are not visible (see the type's docs).
    fn refs_by_name(&self) -> Result<NamedRefs, Error> {
        let mut grouped: BTreeMap<String, Vec<CelRef>> = BTreeMap::new();
        let mut invalid: BTreeMap<String, Error> = BTreeMap::new();
        for found in self.repo.cel_refs_of(&self.remote)? {
            if let Err(e) = validate_layer_name(&found.name) {
                invalid.entry(found.name.clone()).or_insert(e);
            } else if !(found.fetched && found.kind == CelRefKind::Layer) {
                grouped.entry(found.name.clone()).or_default().push(found);
            }
        }
        for refs in grouped.values_mut() {
            refs.sort_by_key(|r| (r.fetched, r.kind == CelRefKind::Draft));
        }
        Ok(NamedRefs { by_name: grouped, invalid: invalid.into_iter().collect() })
    }

    /// What `commit` holds.
    fn read(&self, name: &str, commit: &str) -> Result<Stored, Error> {
        if let Some(stored) = self.cache().get(commit) {
            return Ok(stored.clone());
        }
        let stored = stored_at(&self.repo, name, commit)?;
        self.cache().insert(commit.to_owned(), stored.clone());
        Ok(stored)
    }

    /// The tip of `name` among its `refs`, ordered as `refs_by_name` gives them. The first one
    /// wins, except that a local tombstone does not hide fetched work of the same kind that it
    /// does not include: the removal was of what the user saw, and a teammate's later commit is
    /// news (`Tip::resurfaced`). Fetched work the tombstone does include stays hidden.
    fn resolve(&self, name: &str, refs: Vec<CelRef>) -> Result<Option<Tip>, Error> {
        let locals: Vec<CelRef> = refs.iter().filter(|r| !r.fetched).cloned().collect();
        let mut refs = refs.into_iter();
        let Some(first) = refs.next() else {
            return Ok(None);
        };
        let stored = self.read(name, &first.commit)?;
        if let (Stored::Removed { .. }, false) = (&stored, first.fetched) {
            for theirs in refs.filter(|r| r.fetched && r.kind == first.kind) {
                if self.repo.is_ancestor(&theirs.commit, &first.commit)? {
                    continue;
                }
                let newer = self.read(name, &theirs.commit)?;
                if newer.record().is_some() {
                    return Ok(Some(Tip { found: theirs, locals, stored: newer, resurfaced: true }));
                }
            }
        }
        Ok(Some(Tip { found: first, locals, stored, resurfaced: false }))
    }

    fn tip(&self, name: &str) -> Result<Option<Tip>, Error> {
        let refs = self.refs_by_name()?.by_name.remove(name).unwrap_or_default();
        self.resolve(name, refs)
    }

    fn write_commit(&self, record: &LayerRecord, parent: Option<&str>) -> Result<String, Error> {
        write_record_commit(&self.repo, record, parent.as_slice())
    }

    /// Whether `kind`'s local ref of `name` is what keeps a fetched copy of it removed: only
    /// fetched drafts are visible, so only a draft tombstone has one to hide.
    fn hides_fetched_draft(&self, kind: CelRefKind, name: &str) -> Result<bool, Error> {
        if kind != CelRefKind::Draft {
            return Ok(false);
        }
        Ok(self.repo.ref_commit(&CelRefKind::Draft.ref_name(Some(&self.remote), name))?.is_some())
    }

    /// Tombstones the layer `name` and returns its record; with `only` set, a record of another
    /// origin is refused with `LayerExists`. The swap is on the ref's commit, so a record that
    /// changed since it was read (even into a draft) is not removed.
    fn remove_matching(
        &self,
        name: &str,
        only: Option<LayerOrigin>,
        version: Option<u64>,
    ) -> Result<LayerRecord, Error> {
        let Some(tip) = self.tip(name)? else {
            return Err(Error::UnknownLayer(name.to_owned()));
        };
        let Stored::Live(record) = &tip.stored else {
            return Err(Error::UnknownLayer(name.to_owned()));
        };
        if only.is_some_and(|origin| origin != record.origin) {
            return Err(Error::LayerExists(name.to_owned()));
        }
        if let Some(expected) = version.filter(|expected| *expected != record.version) {
            return Err(Error::StaleVersion { name: name.to_owned(), expected, actual: record.version });
        }
        let text = format!("{TOMBSTONE_HEADER}{}\n", record.version);
        let blob = self.repo.write_blob(text.as_bytes())?;
        let tree = self.repo.write_tree(&[(TOMBSTONE_FILE, TreeKind::Blob, blob.as_str())])?;
        let message = format!("layer {name}: removed");
        let commit = self.repo.write_commit(&tree, &[tip.found.commit.as_str()], record.updated_at, &message)?;
        let target = tip.found.kind.ref_name(None, name);
        let expected = tip.local(tip.found.kind).map(|local| local.commit.as_str());
        match self.repo.transact(&[RefEdit::Set { refname: &target, new: &commit, expected }])? {
            RefSwap::Done => {
                self.cache().insert(commit, Stored::Removed { version: record.version });
                Ok((**record).clone())
            }
            RefSwap::Conflict => match self.tip(name)?.and_then(|t| t.stored.record().cloned()) {
                None => Err(Error::UnknownLayer(name.to_owned())),
                Some(now) if only.is_some_and(|origin| origin != now.origin) => {
                    Err(Error::LayerExists(name.to_owned()))
                }
                Some(now) => {
                    Err(Error::StaleVersion { name: name.to_owned(), expected: record.version, actual: now.version })
                }
            },
        }
    }

    /// Deletes each of `listed` that still holds the commit it was listed with. A ref that moved
    /// or is gone since is left alone: someone wrote to it after the listing, and that write wins.
    fn prune_listed(&self, listed: &[(CelRef, bool)]) -> Pruned {
        let mut pruned = Pruned::default();
        for (found, live) in listed {
            let refname = found.kind.ref_name(None, &found.name);
            let edit = RefEdit::Delete { refname: &refname, expected: &found.commit };
            match self.repo.transact(&[edit]) {
                Ok(RefSwap::Done) => {
                    self.cache().remove(&found.commit);
                    if *live {
                        pruned.removed.push(found.name.clone());
                    }
                }
                Ok(RefSwap::Conflict) => {}
                Err(e) => pruned.failed.push((found.name.clone(), e)),
            }
        }
        pruned
    }
}

impl LayerStore for GitLayerStore {
    fn get(&self, name: &str) -> Result<Option<LayerRecord>, Error> {
        Ok(self.tip(name)?.and_then(|tip| tip.stored.record().cloned()))
    }

    fn list(&self) -> Result<LayerListing, Error> {
        let NamedRefs { by_name, invalid } = self.refs_by_name()?;
        let mut listing = LayerListing { unreadable: invalid, ..LayerListing::default() };
        let mut live = BTreeSet::new();
        for (name, refs) in by_name {
            live.extend(refs.iter().map(|r| r.commit.clone()));
            match self.resolve(&name, refs) {
                Ok(Some(Tip { stored: Stored::Live(record), resurfaced, .. })) => {
                    if resurfaced {
                        listing.resurfaced.push(name);
                    }
                    listing.records.push(*record);
                }
                Ok(_) => {}
                Err(e) => listing.unreadable.push((name, e)),
            }
        }
        self.cache().retain(|commit, _| live.contains(commit));
        Ok(listing)
    }

    fn put(&self, record: LayerRecord) -> Result<LayerRecord, Error> {
        validate_layer_name(&record.name)?;
        let expected_version = record.version;
        let tip = self.tip(&record.name)?;
        check_expected(&record.name, expected_version, tip.as_ref().and_then(|t| t.stored.record()))?;
        let last_version = tip.as_ref().map_or(0, |t| t.stored.version());
        let stored = LayerRecord { version: last_version + 1, ..record };
        let kind = match &tip {
            Some(tip) if expected_version > 0 => tip.found.kind,
            _ => kind_of(stored.origin),
        };
        let parent = tip.as_ref().map(|t| t.found.commit.as_str());
        let commit = self.write_commit(&stored, parent)?;
        let target = kind.ref_name(None, &stored.name);
        let expected_ref = tip.as_ref().and_then(|t| t.local(kind)).map(|f| f.commit.as_str());
        let mut edits = vec![RefEdit::Set { refname: &target, new: &commit, expected: expected_ref }];
        // A name never has live records in both namespaces: a new record checks the other one is
        // empty (or holds only a tombstone, which it takes over) in this very transaction. The
        // exception is a draft tombstone over a fetched draft: it keeps that teammate's draft
        // removed, so it stays and is not "taken over".
        let other = if kind == CelRefKind::Layer { CelRefKind::Draft } else { CelRefKind::Layer };
        let other_ref = other.ref_name(None, &stored.name);
        if expected_version == 0 {
            match tip.as_ref().and_then(|t| t.local(other)) {
                Some(_) if self.hides_fetched_draft(other, &stored.name)? => {}
                Some(tombstone) => edits.push(RefEdit::Delete { refname: &other_ref, expected: &tombstone.commit }),
                None => edits.push(RefEdit::Absent { refname: &other_ref }),
            }
        }
        match self.repo.transact(&edits)? {
            RefSwap::Done => {
                self.cache().insert(commit, Stored::Live(Box::new(stored.clone())));
                Ok(stored)
            }
            RefSwap::Conflict => {
                let now = self.tip(&stored.name)?;
                check_expected(&stored.name, expected_version, now.as_ref().and_then(|t| t.stored.record()))?;
                Err(Error::RefMovedUnderVersion { layer: stored.name })
            }
        }
    }

    fn remove(&self, name: &str) -> Result<LayerRecord, Error> {
        self.remove_matching(name, None, None)
    }

    fn remove_seen(&self, seen: &LayerRecord) -> Result<LayerRecord, Error> {
        self.remove_matching(&seen.name, Some(seen.origin), Some(seen.version))
    }

    fn remove_branch(&self, name: &str) -> Result<LayerRecord, Error> {
        self.remove_matching(name, Some(LayerOrigin::Branch), None)
    }

    fn branch_layers(&self) -> Result<BTreeSet<String>, Error> {
        let mut names = BTreeSet::new();
        for found in self.repo.cel_refs_of(&self.remote)? {
            if found.fetched || found.kind != CelRefKind::Layer || validate_layer_name(&found.name).is_err() {
                continue;
            }
            // A record this build cannot read is reported by `list`; it is not known to be a
            // branch record, so nothing here claims it.
            if let Ok(Stored::Live(record)) = self.read(&found.name, &found.commit)
                && record.origin == LayerOrigin::Branch
            {
                names.insert(found.name);
            }
        }
        Ok(names)
    }

    fn prune_orphans(&self, keep: &BTreeSet<String>) -> Result<Pruned, Error> {
        let mut orphans = Vec::new();
        for found in self.repo.cel_refs_of(&self.remote)? {
            let in_scope = !found.fetched && found.kind == CelRefKind::Layer && !keep.contains(&found.name);
            if !in_scope || validate_layer_name(&found.name).is_err() {
                continue;
            }
            match self.read(&found.name, &found.commit) {
                Ok(Stored::Live(record)) if record.origin == LayerOrigin::Branch => orphans.push((found, true)),
                // A tombstone of a layer that is gone for good has nothing left to hide.
                Ok(Stored::Removed { .. }) => orphans.push((found, false)),
                Ok(Stored::Live(_)) | Err(_) => {}
            }
        }
        Ok(self.prune_listed(&orphans))
    }

    fn seed_from_remote(&self, source: &str) -> Result<Option<LayerRecord>, Error> {
        if validate_layer_name(source).is_err() {
            return Ok(None);
        }
        let Some(commit) = self.repo.ref_commit(&CelRefKind::Layer.ref_name(Some(&self.remote), source))? else {
            return Ok(None);
        };
        Ok(self.read(source, &commit)?.record().filter(|record| record.origin == LayerOrigin::Branch).cloned())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use cel_core::{Id, Kind};

    use super::*;
    use crate::config::{AppConfig, RepoConfig};

    fn id(raw: &str) -> Id {
        Id::new(raw).expect("test ids are valid")
    }

    fn node(raw: &str) -> Node {
        Node {
            id: id(raw),
            kind: Kind::new("service").expect("kind"),
            name: format!("{raw} name"),
            parent_id: None,
            tags: vec!["area:core".to_owned()],
            contract: String::new(),
            code_refs: Vec::new(),
            notes: "n".to_owned(),
            props: Default::default(),
        }
    }

    /// A record touching every field the wire format carries.
    fn golden_record() -> LayerRecord {
        let edge = Edge {
            id: id("e1"),
            from: id("api"),
            to: id("db"),
            kind: Kind::new("calls").expect("kind"),
            label: String::new(),
        };
        let mut changes = Diff::new();
        changes.insert(
            Ref::Node(id("cache")),
            Change { kind: ChangeKind::Added, after: Some(Element::Node(node("cache"))) },
        );
        changes.insert(Ref::Edge(id("e1")), Change { kind: ChangeKind::Removed, after: None });
        changes.insert(
            Ref::Edge(id("e2")),
            Change { kind: ChangeKind::Modified, after: Some(Element::Edge(Edge { id: id("e2"), ..edge })) },
        );
        LayerRecord {
            name: "feat/x".to_owned(),
            origin: LayerOrigin::Branch,
            state: LifecycleState::Proposed,
            changes,
            spec: Some("# Spec\n".to_owned()),
            spec_base: Some("xxh3:0123456789abcdef".to_owned()),
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_005_000,
            narration: Narration::default(),
            branches: Vec::new(),
            pushed: None,
            version: 3,
        }
    }

    fn narrated_record() -> LayerRecord {
        let annotation = |raw: &str, anchor, kind, severity, status, created_at| Annotation {
            id: id(raw),
            anchor,
            kind,
            severity,
            status,
            status_by: match status {
                AnnotationStatus::Open => None,
                AnnotationStatus::Resolved => Some("triager".to_owned()),
                AnnotationStatus::Dismissed => Some("agent-1".to_owned()),
            },
            text: format!("text of {raw}\nsecond line"),
            author: "reviewer".to_owned(),
            created_at,
            updated_at: created_at + 1,
        };
        LayerRecord {
            narration: Narration {
                description: Some(Description {
                    text: "Adds a cache in front of the database.".to_owned(),
                    author: "agent-1".to_owned(),
                    updated_at: 1_700_000_004_000,
                    changes_digest: "xxh3:00000000000000ff".to_owned(),
                }),
                annotations: vec![
                    annotation(
                        "a1",
                        Anchor::Layer,
                        AnnotationKind::Question,
                        AnnotationSeverity::Info,
                        AnnotationStatus::Open,
                        1_700_000_001_000,
                    ),
                    annotation(
                        "a2",
                        Anchor::Node(id("cache")),
                        AnnotationKind::Gap,
                        AnnotationSeverity::Must,
                        AnnotationStatus::Resolved,
                        1_700_000_002_000,
                    ),
                    annotation(
                        "a3",
                        Anchor::Edge(id("e2")),
                        AnnotationKind::Risk,
                        AnnotationSeverity::Should,
                        AnnotationStatus::Dismissed,
                        1_700_000_003_000,
                    ),
                ],
            },
            ..golden_record()
        }
    }

    #[test]
    fn test_record_to_json_matches_the_golden_v1_file() {
        let json = record_to_json(&golden_record()).expect("encode");
        assert_eq!(json, include_str!("../../tests/golden/record-v1.json"), "the record.json of version 1 changed");
    }

    #[test]
    fn test_record_from_files_reads_the_golden_v1_file() {
        let golden = include_str!("../../tests/golden/record-v1.json");
        let read = record_from_files("feat/x", golden.as_bytes(), Some(b"# Spec\n".to_vec())).expect("decode");
        assert_eq!(read, golden_record());
    }

    #[test]
    fn test_record_to_json_matches_the_golden_v2_file() {
        let json = record_to_json(&narrated_record()).expect("encode");
        assert_eq!(json, include_str!("../../tests/golden/record-v2.json"), "the record.json of version 2 changed");
    }

    #[test]
    fn test_record_from_files_reads_the_golden_v2_file() {
        let golden = include_str!("../../tests/golden/record-v2.json");
        let read = record_from_files("feat/x", golden.as_bytes(), Some(b"# Spec\n".to_vec())).expect("decode");
        assert_eq!(read, narrated_record());
    }

    #[test]
    fn test_record_with_branches_round_trips_as_version_3() {
        let branch = |codebase: &str, merged| LinkedBranch {
            codebase: codebase.to_owned(),
            branch: "feat/x".to_owned(),
            commit: "a".repeat(40),
            merged,
        };
        let linked = LayerRecord { branches: vec![branch("api", true), branch("web", false)], ..narrated_record() };
        let json = record_to_json(&linked).expect("encode");
        assert!(json.contains("\"version\": 3,"), "{json}");
        let read = |json: &str| record_from_files("feat/x", json.as_bytes(), Some(b"# Spec\n".to_vec()));
        assert_eq!(read(&json).expect("decode"), linked);
        for (name, broken) in [
            ("in a version 2 record", json.replace("\"version\": 3,", "\"version\": 2,")),
            ("listed twice", json.replace("\"web\"", "\"api\"")),
            ("no commit id", json.replacen(&"a".repeat(40), "-x", 1)),
        ] {
            assert!(matches!(read(&broken), Err(Error::CorruptRecord { .. })), "{name}");
        }
    }

    #[test]
    fn test_record_keeps_what_was_pushed_in_version_4() {
        let pushed = PushedLayer {
            branch: "cel/feat/x-1".to_owned(),
            link: Some("https://h.test/new".to_owned()),
            sent: vec![golden_record().changes, Diff::default()],
            replaced: Diff::default(),
        };
        let record = LayerRecord { pushed: Some(pushed), ..narrated_record() };
        let json = record_to_json(&record).expect("encode");
        assert!(json.contains("\"version\": 4,"), "{json}");
        let read = |json: &str| record_from_files("feat/x", json.as_bytes(), Some(b"# Spec\n".to_vec()));
        assert_eq!(read(&json).expect("decode"), record);
        for (name, broken) in [
            ("in a version 3 record", json.replace("\"version\": 4,", "\"version\": 3,")),
            ("a link that runs code", json.replace("https://h.test/new", "javascript:alert(1)")),
        ] {
            assert!(matches!(read(&broken), Err(Error::CorruptRecord { .. })), "{name}");
        }
    }

    #[test]
    fn test_record_to_json_omits_empty_narration_and_stays_version_1() {
        let json = record_to_json(&golden_record()).expect("encode");
        assert!(!json.contains("description") && !json.contains("annotations"), "{json}");
        assert!(json.contains("\"version\": 1,"), "{json}");
        let only_description = LayerRecord {
            narration: Narration { annotations: Vec::new(), ..narrated_record().narration },
            ..golden_record()
        };
        assert!(record_to_json(&only_description).expect("encode").contains("\"version\": 2,"));
    }

    #[test]
    fn test_record_from_files_version_contract_table() {
        let golden: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/golden/record-v2.json")).expect("json");
        let plain: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/golden/record-v1.json")).expect("json");
        let versioned = |base: &serde_json::Value, version: u64| {
            let mut value = base.clone();
            value["version"] = version.into();
            serde_json::to_vec(&value).expect("json")
        };
        assert!(record_from_files("feat/x", &versioned(&plain, 1), None).is_ok());
        assert!(record_from_files("feat/x", &versioned(&plain, 2), None).is_ok(), "version 2 may be empty");
        assert!(record_from_files("feat/x", &versioned(&golden, 2), None).is_ok());
        let v1_with_narration = record_from_files("feat/x", &versioned(&golden, 1), None);
        assert!(matches!(v1_with_narration, Err(Error::CorruptRecord { .. })), "{v1_with_narration:?}");
        for version in [0, 5] {
            let result = record_from_files("feat/x", &versioned(&golden, version), None);
            assert!(matches!(result, Err(Error::UnsupportedRecord { version: v, .. }) if v == version), "{result:?}");
        }
    }

    #[test]
    fn test_record_from_files_refuses_bad_narration() {
        let golden: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/golden/record-v2.json")).expect("json");
        let annotation = |index: usize| golden["annotations"][index].clone();
        let with = |edit: &dyn Fn(&mut serde_json::Value)| {
            let mut value = golden.clone();
            edit(&mut value);
            serde_json::to_vec(&value).expect("json")
        };
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("unknown record field", with(&|v| v["extra"] = true.into())),
            ("unknown description field", with(&|v| v["description"]["extra"] = 1.into())),
            ("unknown annotation field", with(&|v| v["annotations"][0]["extra"] = 1.into())),
            ("unknown anchor field", with(&|v| v["annotations"][1]["anchor"]["extra"] = 1.into())),
            ("duplicate id", with(&|v| v["annotations"][1] = annotation(0))),
            ("invalid id", with(&|v| v["annotations"][0]["id"] = "../x".into())),
            ("bad kind", with(&|v| v["annotations"][0]["kind"] = "idea".into())),
            ("bad severity", with(&|v| v["annotations"][0]["severity"] = "Must".into())),
            ("bad status", with(&|v| v["annotations"][0]["status"] = "done".into())),
            ("bad anchor type", with(&|v| v["annotations"][0]["anchor"] = serde_json::json!({"type": "machine"}))),
            ("node anchor without id", with(&|v| v["annotations"][0]["anchor"] = serde_json::json!({"type": "node"}))),
            ("annotations not a list", with(&|v| v["annotations"] = "none".into())),
            ("blank annotation text", with(&|v| v["annotations"][0]["text"] = " \n".into())),
            ("control character in annotation text", with(&|v| v["annotations"][0]["text"] = "a\u{1b}[2J".into())),
            (
                "oversize annotation text",
                with(&|v| v["annotations"][0]["text"] = "x".repeat(STORED_TEXT_MAX_BYTES + 1).into()),
            ),
            ("blank description", with(&|v| v["description"]["text"] = "".into())),
            ("control character in description", with(&|v| v["description"]["text"] = "a\u{7}".into())),
            (
                "oversize description",
                with(&|v| v["description"]["text"] = "x".repeat(STORED_TEXT_MAX_BYTES + 1).into()),
            ),
            ("blank status_by", with(&|v| v["annotations"][1]["status_by"] = " ".into())),
            ("multi-line status_by", with(&|v| v["annotations"][1]["status_by"] = "a\nb".into())),
            ("blank author", with(&|v| v["annotations"][0]["author"] = " ".into())),
            ("multi-line author", with(&|v| v["annotations"][0]["author"] = "a\nb".into())),
            ("oversize author", with(&|v| v["description"]["author"] = "a".repeat(STORED_AUTHOR_MAX_CHARS + 1).into())),
            (
                "too many annotations",
                with(&|v| {
                    v["annotations"] = (0..=STORED_ANNOTATIONS_MAX)
                        .map(|n| {
                            let mut annotation = annotation(0);
                            annotation["id"] = format!("a{n}").into();
                            annotation
                        })
                        .collect::<Vec<_>>()
                        .into();
                }),
            ),
        ];
        for (why, json) in cases {
            let result = record_from_files("feat/x", &json, None);
            assert!(matches!(result, Err(Error::CorruptRecord { .. })), "{why}: {result:?}");
        }
    }

    #[test]
    fn test_changes_digest_follows_the_changes() {
        let digest = changes_digest(&golden_record().changes).expect("digest");
        assert_eq!(digest, "xxh3:d3ffdb46ba6dcc72", "the wire form of the golden record's changes moved");
        assert_eq!(digest, changes_digest(&golden_record().changes).expect("digest"));
        assert!(digest.starts_with("xxh3:") && digest.len() == 5 + 16, "{digest}");
        let mut other = golden_record().changes;
        other.remove(&Ref::Edge(id("e1")));
        assert_ne!(digest, changes_digest(&other).expect("digest"));
        assert_ne!(digest, changes_digest(&Diff::new()).expect("digest"));
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git").arg("-C").arg(dir).args(args).output().expect("git runs");
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).expect("utf8").trim().to_owned()
    }

    fn store_in(dir: &Path) -> GitLayerStore {
        git(dir, &["init", "-q", "-b", "main"]);
        GitLayerStore::new(GitRepo::new(dir, &AppConfig::default(), &RepoConfig::default()).expect("repo"))
    }

    fn record(name: &str, origin: LayerOrigin) -> LayerRecord {
        LayerRecord { name: name.to_owned(), origin, ..golden_record() }
    }

    #[test]
    fn test_prune_listed_leaves_a_ref_that_moved_since_it_was_listed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store_in(dir.path());
        let first = store.put(LayerRecord { version: 0, ..record("moved", LayerOrigin::Branch) }).expect("put");
        store.put(LayerRecord { version: 0, ..record("still", LayerOrigin::Branch) }).expect("put");
        let listed: Vec<(CelRef, bool)> = store.repo.cel_refs().expect("refs").into_iter().map(|r| (r, true)).collect();
        // Someone writes to `moved` after the listing; `still` is as listed.
        store.put(first).expect("update");

        let pruned = store.prune_listed(&listed);
        assert_eq!(pruned.removed, ["still"]);
        assert!(pruned.failed.is_empty(), "{:?}", pruned.failed);
        assert!(store.get("moved").expect("get").is_some(), "the newer write wins");
        assert!(store.get("still").expect("get").is_none());
        let again = store.prune_listed(&listed);
        assert!(again.removed.is_empty() && again.failed.is_empty(), "already gone is success");
    }

    #[test]
    fn test_transact_conflicts_when_a_required_absent_ref_exists_and_changes_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store_in(dir.path());
        store.put(LayerRecord { version: 0, ..record("x", LayerOrigin::Draft) }).expect("put");
        let blob = store.repo.write_blob(b"b").expect("blob");
        let tree = store.repo.write_tree(&[("f", TreeKind::Blob, blob.as_str())]).expect("tree");
        let commit = store.repo.write_commit(&tree, &[], 0, "m").expect("commit");
        let (target, other) = ("refs/cel/layers/x", "refs/cel/drafts/x");
        let edits =
            [RefEdit::Set { refname: target, new: &commit, expected: None }, RefEdit::Absent { refname: other }];
        assert_eq!(store.repo.transact(&edits).expect("transact"), RefSwap::Conflict);
        assert_eq!(store.repo.ref_commit(target).expect("lookup"), None, "the other edit did not happen either");
    }
}
