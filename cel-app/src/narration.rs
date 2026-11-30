use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use cel_core::{Id, MAX_ID_LEN};
use xxhash_rust::xxh3::xxh3_64;

use crate::config::NarrationLimits;
use crate::error::Error;

/// What agents say about a layer: a description of what it does and annotations anchored on the
/// graph. It lives in the layer's record and never in the shared base model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Narration {
    pub description: Option<Description>,
    /// In the order they were added; ids are unique within one layer.
    pub annotations: Vec<Annotation>,
}

impl Narration {
    pub fn is_empty(&self) -> bool {
        self.description.is_none() && self.annotations.is_empty()
    }
}

/// The plain-text account of what a layer is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Description {
    pub text: String,
    pub author: String,
    /// Milliseconds since the Unix epoch.
    pub updated_at: u64,
    /// Digest of the layer's changes when the text was written (see `changes_digest`); the
    /// description is stale once the layer's current changes digest differently.
    pub changes_digest: String,
}

/// A remark on one place of the graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Annotation {
    pub id: Id,
    pub anchor: Anchor,
    pub kind: AnnotationKind,
    pub severity: AnnotationSeverity,
    pub status: AnnotationStatus,
    /// Who last changed `status`; `None` while it never changed from open.
    pub status_by: Option<String>,
    pub text: String,
    pub author: String,
    /// Milliseconds since the Unix epoch.
    pub created_at: u64,
    /// Milliseconds since the Unix epoch; moves on every status change.
    pub updated_at: u64,
}

/// What an annotation is about. An element anchor names an element of the base or of the layer's
/// branch model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Anchor {
    Layer,
    Node(Id),
    Edge(Id),
}

impl fmt::Display for Anchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Layer => f.write_str("layer"),
            Self::Node(id) => write!(f, "node:{}", id.as_str()),
            Self::Edge(id) => write!(f, "edge:{}", id.as_str()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnnotationKind {
    Gap,
    Risk,
    Question,
    Decision,
    Note,
}

/// Ordered by urgency, so the most urgent of a set is its `max`: `Must > Should > Info`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AnnotationSeverity {
    Info,
    Should,
    Must,
}

/// Ordered by how final the status is: `Open < Resolved < Dismissed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AnnotationStatus {
    Open,
    Resolved,
    Dismissed,
}

/// `Display` and `FromStr` for an enum spelled as lowercase words: the one place a word becomes
/// a variant, so the wire, the CLI and the tools agree.
macro_rules! word_enum {
    ($name:ident, $field:expr, { $($variant:ident => $word:literal),+ $(,)? }) => {
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(match self {
                    $(Self::$variant => $word),+
                })
            }
        }

        impl FromStr for $name {
            type Err = Error;

            fn from_str(input: &str) -> Result<Self, Error> {
                match input {
                    $($word => Ok(Self::$variant),)+
                    other => Err(Error::UnknownNarrationWord { field: $field, value: other.to_owned() }),
                }
            }
        }
    };
}

word_enum!(AnnotationKind, NarrationField::Kind, {
    Gap => "gap", Risk => "risk", Question => "question", Decision => "decision", Note => "note",
});
word_enum!(AnnotationSeverity, NarrationField::Severity, { Info => "info", Should => "should", Must => "must" });
word_enum!(AnnotationStatus, NarrationField::Status, { Open => "open", Resolved => "resolved", Dismissed => "dismissed" });

/// What a caller supplies to add an annotation; the app adds the id, status and timestamps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewAnnotation {
    pub anchor: Anchor,
    pub kind: AnnotationKind,
    pub severity: AnnotationSeverity,
    pub text: String,
    pub author: String,
}

/// A layer's narration as adapters show it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NarrationView {
    pub description: Option<DescriptionView>,
    /// Ordered by `created_at`, then id.
    pub annotations: Vec<AnnotationView>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DescriptionView {
    pub description: Description,
    /// The layer's changes differ from the ones the description was written against.
    pub stale: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnnotationView {
    pub annotation: Annotation,
    /// The anchor names an element that is in neither the base nor the layer's branch model.
    /// A node the layer removes is not orphaned: the base still has it, drawn as removed.
    pub orphaned: bool,
}

/// The piece of narration a refusal is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NarrationField {
    Description,
    Annotation,
    Author,
    Kind,
    Severity,
    Status,
    /// An agent's plain-language summary of what a code change does to one node.
    ChangeSummary,
}

impl NarrationField {
    /// What `NarrationLimits` counts the field's length in.
    pub fn unit(self) -> &'static str {
        match self {
            Self::Author | Self::ChangeSummary => "characters",
            _ => "bytes",
        }
    }

    /// Text spans lines; an author and a change summary are one line.
    fn allows_line_breaks(self) -> bool {
        !matches!(self, Self::Author | Self::ChangeSummary)
    }
}

impl fmt::Display for NarrationField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Description => "description",
            Self::Annotation => "annotation",
            Self::Author => "author",
            Self::Kind => "annotation kind",
            Self::Severity => "annotation severity",
            Self::Status => "annotation status",
            Self::ChangeSummary => "change summary",
        })
    }
}

/// Fails unless `text` is usable narration whatever the limits: not blank, and free of control
/// characters (newline and tab excepted, except in an author). Applied to what an agent sends and
/// to what a stored record claims, so a record from outside is held to the same content rules.
pub(crate) fn check_content(field: NarrationField, text: &str) -> Result<(), Error> {
    if text.trim().is_empty() {
        return Err(Error::EmptyNarrationText { field });
    }
    let allowed = |c: char| field.allows_line_breaks() && matches!(c, '\n' | '\t');
    if let Some(character) = text.chars().find(|&c| c.is_control() && !allowed(c)) {
        return Err(Error::NarrationControlChar { field, character });
    }
    Ok(())
}

impl Description {
    /// Validates `text` and `author` against `limits`.
    pub fn new(
        text: &str,
        author: &str,
        updated_at: u64,
        changes_digest: String,
        limits: &NarrationLimits,
    ) -> Result<Self, Error> {
        limits.check_description(text)?;
        limits.check_author(author)?;
        Ok(Self { text: text.to_owned(), author: author.to_owned(), updated_at, changes_digest })
    }
}

impl Annotation {
    /// An open annotation created at `now`; validates `new` against `limits`.
    pub fn new(id: Id, new: NewAnnotation, now: u64, limits: &NarrationLimits) -> Result<Self, Error> {
        limits.check_annotation(&new.text)?;
        limits.check_author(&new.author)?;
        Ok(Self {
            id,
            anchor: new.anchor,
            kind: new.kind,
            severity: new.severity,
            status: AnnotationStatus::Open,
            status_by: None,
            text: new.text,
            author: new.author,
            created_at: now,
            updated_at: now,
        })
    }
}

/// Something a merge decided that a person may want to know. A note is derived from the two sides,
/// so every store that merges the same inputs reports it again.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MergeNote {
    /// Two stores minted the same id for different annotations; `to` is the id the later one got.
    AnnotationRekeyed { from: Id, to: Id },
    /// Both sides rewrote the description; the older text survives only in git history.
    DescriptionSuperseded { kept_author: String, superseded_author: String, superseded_updated_at: u64 },
    /// The merged layer holds more annotations than `NarrationLimits` lets an agent add. Nothing
    /// was dropped.
    OverLimit { count: usize, limit: usize },
}

impl fmt::Display for MergeNote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AnnotationRekeyed { from, to } => {
                write!(f, "two different annotations shared the id {}; one is now {}", from.as_str(), to.as_str())
            }
            Self::DescriptionSuperseded { kept_author, superseded_author, superseded_updated_at } => write!(
                f,
                "the description by {superseded_author} (updated at {superseded_updated_at}) was superseded by a newer one by {kept_author}"
            ),
            Self::OverLimit { count, limit } => {
                write!(f, "{count} annotations, over the limit of {limit}; none were dropped")
            }
        }
    }
}

/// The narration of two sides combined, and what the combining decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NarrationMerge {
    pub narration: Narration,
    /// Sorted, so the order does not depend on which side was `ours`.
    pub notes: Vec<MergeNote>,
}

/// The value both sides agree on, or the one side that changed it from `base`; `None` when both
/// changed it differently. Without a `base` every difference counts as a change on both sides.
pub(crate) fn three_way<'a, T: PartialEq>(base: Option<&T>, ours: &'a T, theirs: &'a T) -> Option<&'a T> {
    if ours == theirs || base == Some(theirs) {
        Some(ours)
    } else if base == Some(ours) {
        Some(theirs)
    } else {
        None
    }
}

/// Combines the narration of two stores of one layer. Annotations are a union by id (a dismissal is
/// the only removal, so nothing needs a base); the description is a three-way merge against `base`,
/// the common ancestor, whose absence reads as no narration at all.
///
/// Commutative and idempotent: swapping `ours` and `theirs`, or merging a result again with either
/// input, gives the same narration. Annotations come out ordered by `(created_at, id)`.
///
/// A re-keyed annotation always gets an id derived from the id it was minted with, whatever it was
/// merged with before, so grouping merges differently cannot give one annotation two ids.
///
/// Refuses with `IdCollisionUnresolved` when re-keying a colliding annotation never finds a free id.
pub(crate) fn merge_narration(
    base: Option<&Narration>,
    ours: &Narration,
    theirs: &Narration,
) -> Result<NarrationMerge, IdCollisionUnresolved> {
    let mut notes = Vec::new();
    let annotations = merge_annotations(&ours.annotations, &theirs.annotations, &mut notes, MAX_REKEY_ATTEMPTS)?;
    let no_description = None;
    let base_description = base.map_or(&no_description, |narration| &narration.description);
    let description = merge_description(base_description, &ours.description, &theirs.description, &mut notes);
    notes.sort();
    Ok(NarrationMerge { narration: Narration { description, annotations }, notes })
}

fn merge_description(
    base: &Option<Description>,
    ours: &Option<Description>,
    theirs: &Option<Description>,
    notes: &mut Vec<MergeNote>,
) -> Option<Description> {
    if let Some(agreed) = three_way(Some(base), ours, theirs) {
        return agreed.clone();
    }
    // Both rewrote it: the newer one wins and `None` (a cleared description) counts as oldest.
    let key = |d: &Option<Description>| {
        d.as_ref().map(|d| (d.updated_at, d.author.clone(), d.text.clone(), d.changes_digest.clone()))
    };
    let (kept, superseded) = if key(ours) >= key(theirs) { (ours, theirs) } else { (theirs, ours) };
    if let (Some(kept), Some(superseded)) = (kept, superseded) {
        notes.push(MergeNote::DescriptionSuperseded {
            kept_author: kept.author.clone(),
            superseded_author: superseded.author.clone(),
            superseded_updated_at: superseded.updated_at,
        });
    }
    kept.clone()
}

/// The fields of an annotation that never change after it is created, as bytes that are the same in
/// every build: each field is length-prefixed so no two annotations share an encoding.
fn immutable_bytes(a: &Annotation) -> Vec<u8> {
    let mut out = Vec::new();
    let mut field = |bytes: &[u8]| {
        out.extend_from_slice(&u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
        out.extend_from_slice(bytes);
    };
    field(a.anchor.to_string().as_bytes());
    field(a.kind.to_string().as_bytes());
    field(a.severity.to_string().as_bytes());
    field(a.text.as_bytes());
    field(a.author.as_bytes());
    field(&a.created_at.to_le_bytes());
    out
}

/// Whether `a` and `b` are the same annotation at two moments, not two annotations sharing an id.
fn same_annotation(a: &Annotation, b: &Annotation) -> bool {
    a.anchor == b.anchor
        && a.kind == b.kind
        && a.severity == b.severity
        && a.text == b.text
        && a.author == b.author
        && a.created_at == b.created_at
}

/// What decides which of two moments of one annotation is the later: a status change moves
/// `updated_at`, and the rest only breaks ties so equal timestamps resolve the same way everywhere.
fn moment_of(a: &Annotation) -> (u64, AnnotationStatus, &Option<String>) {
    (a.updated_at, a.status, &a.status_by)
}

/// The `-<16 hex>` tail a colliding annotation's id gets: a digest of its immutable content, so
/// every store that meets the collision picks the same one. `attempt` salts the digest when the
/// id is already taken by something else; it is 0 unless that digest collides.
fn rekey_suffix(a: &Annotation, attempt: u32) -> String {
    let mut bytes = immutable_bytes(a);
    if attempt > 0 {
        bytes.extend_from_slice(&attempt.to_le_bytes());
    }
    format!("-{:016x}", xxh3_64(&bytes))
}

/// The id a colliding annotation gets: `root` (shortened to fit) and its re-key suffix.
pub(crate) fn rekeyed_id(root: &Id, a: &Annotation, attempt: u32) -> Result<Id, IdCollisionUnresolved> {
    let suffix = rekey_suffix(a, attempt);
    let keep = MAX_ID_LEN - suffix.len();
    let head: String = root.as_str().chars().take(keep).collect();
    Id::new(format!("{head}{suffix}")).map_err(|_| IdCollisionUnresolved { id: root.clone() })
}

/// The id `a` was minted with: its own re-key suffix, if its id ends in one, stripped off. Re-keyed
/// ids are always derived from this root, so they do not depend on which merges came before. An id
/// with no room to spare is left alone: it may have been shortened, so its root is unknowable.
fn root_id(a: &Annotation, max_rekeys: u32) -> Result<Id, IdCollisionUnresolved> {
    let keep = MAX_ID_LEN - rekey_suffix(a, 0).len();
    for attempt in 0..=max_rekeys {
        let head = a.id.as_str().strip_suffix(rekey_suffix(a, attempt).as_str());
        if let Some(head) = head.filter(|head| !head.is_empty() && head.len() < keep) {
            return Id::new(head).map_err(|_| IdCollisionUnresolved { id: a.id.clone() });
        }
    }
    Ok(a.id.clone())
}

/// Re-keys one colliding annotation at most this many times. Each attempt salts the digest, so
/// more than a couple means the ids are being forged, not that chance struck.
pub(crate) const MAX_REKEY_ATTEMPTS: u32 = 8;

/// Two annotations kept colliding on their id however often one was re-keyed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IdCollisionUnresolved {
    pub id: Id,
}

fn merge_annotations(
    ours: &[Annotation],
    theirs: &[Annotation],
    notes: &mut Vec<MergeNote>,
    max_rekeys: u32,
) -> Result<Vec<Annotation>, IdCollisionUnresolved> {
    let mut all: Vec<Annotation> = ours.iter().chain(theirs).cloned().collect();
    for annotation in &mut all {
        annotation.id = root_id(annotation, max_rekeys)?;
    }
    // A total order over everything, so the id a collision keeps never depends on argument order.
    all.sort_by_cached_key(|a| {
        (a.created_at, immutable_bytes(a), a.id.clone(), a.updated_at, a.status, a.status_by.clone())
    });
    let mut merged: BTreeMap<Id, Annotation> = BTreeMap::new();
    for mut annotation in all {
        let original = annotation.id.clone();
        let mut attempt = 0;
        loop {
            let slot = merged
                .get(&annotation.id)
                .map(|taken| same_annotation(taken, &annotation).then(|| moment_of(&annotation) > moment_of(taken)));
            match slot {
                None => {
                    if annotation.id != original {
                        notes.push(MergeNote::AnnotationRekeyed { from: original, to: annotation.id.clone() });
                    }
                    merged.insert(annotation.id.clone(), annotation);
                    break;
                }
                Some(Some(later)) => {
                    if later {
                        merged.insert(annotation.id.clone(), annotation);
                    }
                    break;
                }
                Some(None) => {
                    if attempt >= max_rekeys {
                        return Err(IdCollisionUnresolved { id: original });
                    }
                    annotation.id = rekeyed_id(&original, &annotation, attempt)?;
                    attempt += 1;
                }
            }
        }
    }
    let mut annotations: Vec<Annotation> = merged.into_values().collect();
    annotations.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    Ok(annotations)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_word_enums_round_trip_and_refuse_bad_words() {
        for kind in [
            AnnotationKind::Gap,
            AnnotationKind::Risk,
            AnnotationKind::Question,
            AnnotationKind::Decision,
            AnnotationKind::Note,
        ] {
            assert_eq!(kind.to_string().parse::<AnnotationKind>().expect("parse"), kind);
        }
        for severity in [AnnotationSeverity::Info, AnnotationSeverity::Should, AnnotationSeverity::Must] {
            assert_eq!(severity.to_string().parse::<AnnotationSeverity>().expect("parse"), severity);
        }
        for status in [AnnotationStatus::Open, AnnotationStatus::Resolved, AnnotationStatus::Dismissed] {
            assert_eq!(status.to_string().parse::<AnnotationStatus>().expect("parse"), status);
        }
        assert!(matches!(
            "Gap".parse::<AnnotationKind>(),
            Err(Error::UnknownNarrationWord { field: NarrationField::Kind, .. })
        ));
        assert!("".parse::<AnnotationSeverity>().is_err());
        assert!("done".parse::<AnnotationStatus>().is_err());
    }

    #[test]
    fn test_severity_orders_must_above_should_above_info() {
        let all = [AnnotationSeverity::Should, AnnotationSeverity::Must, AnnotationSeverity::Info];
        assert_eq!(all.into_iter().max(), Some(AnnotationSeverity::Must));
        assert!(AnnotationSeverity::Should > AnnotationSeverity::Info);
    }

    fn id(raw: &str) -> Id {
        Id::new(raw).expect("test ids are valid")
    }

    fn annotation(raw_id: &str, text: &str, created_at: u64) -> Annotation {
        Annotation {
            id: id(raw_id),
            anchor: Anchor::Layer,
            kind: AnnotationKind::Note,
            severity: AnnotationSeverity::Info,
            status: AnnotationStatus::Open,
            status_by: None,
            text: text.to_owned(),
            author: "ann".to_owned(),
            created_at,
            updated_at: created_at,
        }
    }

    fn moved(mut a: Annotation, status: AnnotationStatus, by: &str, updated_at: u64) -> Annotation {
        a.status = status;
        a.status_by = Some(by.to_owned());
        a.updated_at = updated_at;
        a
    }

    fn description(text: &str, author: &str, updated_at: u64) -> Description {
        Description {
            text: text.to_owned(),
            author: author.to_owned(),
            updated_at,
            changes_digest: "xxh3:0".to_owned(),
        }
    }

    fn narration(description: Option<Description>, annotations: Vec<Annotation>) -> Narration {
        Narration { description, annotations }
    }

    fn annotations_only(annotations: Vec<Annotation>) -> Narration {
        narration(None, annotations)
    }

    fn merged(base: Option<&Narration>, ours: &Narration, theirs: &Narration) -> NarrationMerge {
        let forward = merge_narration(base, ours, theirs).expect("ids resolve");
        let backward = merge_narration(base, theirs, ours).expect("ids resolve");
        assert_eq!(forward, backward, "merge must not depend on which side is ours");
        assert_eq!(merge_narration(base, &forward.narration, ours).expect("ids resolve").narration, forward.narration);
        assert_eq!(
            merge_narration(base, &forward.narration, theirs).expect("ids resolve").narration,
            forward.narration
        );
        forward
    }

    /// `(id, status)` of each annotation, in output order.
    fn summary(narration: &Narration) -> Vec<(String, AnnotationStatus)> {
        narration.annotations.iter().map(|a| (a.id.as_str().to_owned(), a.status)).collect()
    }

    #[test]
    fn test_merge_narration_annotation_table() {
        use AnnotationStatus::{Dismissed, Open, Resolved};
        let a = annotation("a", "one", 1);
        let b = annotation("b", "two", 2);
        type Case = (&'static str, Vec<Annotation>, Vec<Annotation>, Vec<(&'static str, AnnotationStatus)>);
        let cases: Vec<Case> = vec![
            ("both empty", vec![], vec![], vec![]),
            ("disjoint adds union", vec![a.clone()], vec![b.clone()], vec![("a", Open), ("b", Open)]),
            (
                "resolved on one side",
                vec![a.clone()],
                vec![moved(a.clone(), Resolved, "bob", 5)],
                vec![("a", Resolved)],
            ),
            (
                "newer dismiss beats older resolve",
                vec![moved(a.clone(), Resolved, "bob", 5)],
                vec![moved(a.clone(), Dismissed, "cy", 7)],
                vec![("a", Dismissed)],
            ),
            (
                "newer resolve beats older dismiss",
                vec![moved(a.clone(), Dismissed, "cy", 5)],
                vec![moved(a.clone(), Resolved, "bob", 7)],
                vec![("a", Resolved)],
            ),
            (
                "equal updated_at: the more final status wins",
                vec![moved(a.clone(), Resolved, "bob", 5)],
                vec![moved(a.clone(), Dismissed, "cy", 5)],
                vec![("a", Dismissed)],
            ),
            (
                "reopen after resolve",
                vec![moved(a.clone(), Resolved, "bob", 5)],
                vec![moved(moved(a.clone(), Resolved, "bob", 5), Open, "cy", 9)],
                vec![("a", Open)],
            ),
            (
                "output ordered by created_at then id",
                vec![b.clone(), annotation("c", "three", 1)],
                vec![a.clone()],
                vec![("a", Open), ("c", Open), ("b", Open)],
            ),
        ];
        for (name, ours, theirs, expected) in cases {
            let result = merged(None, &annotations_only(ours), &annotations_only(theirs));
            let expected: Vec<(String, AnnotationStatus)> =
                expected.into_iter().map(|(id, status)| (id.to_owned(), status)).collect();
            assert_eq!(summary(&result.narration), expected, "{name}");
            assert!(result.notes.is_empty(), "{name}: {:?}", result.notes);
        }
    }

    #[test]
    fn test_merge_narration_equal_updated_at_same_status_breaks_tie_on_status_by() {
        let a = annotation("a", "one", 1);
        let ours = annotations_only(vec![moved(a.clone(), AnnotationStatus::Resolved, "bob", 5)]);
        let theirs = annotations_only(vec![moved(a, AnnotationStatus::Resolved, "cy", 5)]);
        let result = merged(None, &ours, &theirs);
        assert_eq!(result.narration.annotations[0].status_by.as_deref(), Some("cy"));
    }

    #[test]
    fn test_merge_annotations_refuses_when_rekeying_runs_out_of_attempts() {
        let ours = [annotation("dup", "from ann", 1)];
        let theirs = [annotation("dup", "from bob", 2)];
        let mut notes = Vec::new();
        let refused = merge_annotations(&ours, &theirs, &mut notes, 0);
        assert_eq!(refused, Err(IdCollisionUnresolved { id: id("dup") }));
        assert!(notes.is_empty(), "no rekey is announced when none landed: {notes:?}");
        assert!(merge_annotations(&ours, &theirs, &mut notes, 1).is_ok());
        assert_eq!(notes.len(), 1);
    }

    #[test]
    fn test_merge_narration_id_collision_keeps_both_with_stable_rekey() {
        let first = annotation("dup", "from ann", 1);
        let second = annotation("dup", "from bob", 2);
        let result = merged(None, &annotations_only(vec![first.clone()]), &annotations_only(vec![second.clone()]));
        let kept: Vec<&Annotation> = result.narration.annotations.iter().collect();
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].id.as_str(), "dup");
        assert_eq!(kept[0].text, "from ann");
        assert!(kept[1].id.as_str().starts_with("dup-"));
        assert_eq!(kept[1].id.as_str().len(), "dup-".len() + 16);
        assert_eq!(kept[1].text, "from bob");
        assert_eq!(result.notes, vec![MergeNote::AnnotationRekeyed { from: id("dup"), to: kept[1].id.clone() }]);

        let later = moved(second, AnnotationStatus::Resolved, "ann", 9);
        let again = merged(None, &result.narration, &annotations_only(vec![later]));
        assert_eq!(again.narration.annotations.len(), 2, "a later move of the rekeyed one stays one annotation");
        assert_eq!(again.narration.annotations[1].status, AnnotationStatus::Resolved);
    }

    #[test]
    fn test_merge_narration_rekey_is_associative_when_a_rekeyed_id_is_taken() {
        let y = annotation("dup", "from y", 1);
        let x = annotation("dup", "from x", 3);
        let forged = annotation(rekeyed_id(&id("dup"), &x, 0).expect("fits").as_str(), "forged", 2);
        let sides = [annotations_only(vec![y]), annotations_only(vec![x]), annotations_only(vec![forged])];
        let fold = |order: [usize; 3]| {
            let first = merge_narration(None, &sides[order[0]], &sides[order[1]]).expect("ids resolve").narration;
            merge_narration(None, &first, &sides[order[2]]).expect("ids resolve").narration
        };
        let expected = fold([0, 1, 2]);
        assert_eq!(expected.annotations.len(), 3);
        for order in [[0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]] {
            assert_eq!(fold(order), expected, "order {order:?}");
        }
        let rest = merge_narration(None, &sides[1], &sides[2]).expect("ids resolve").narration;
        assert_eq!(merge_narration(None, &sides[0], &rest).expect("ids resolve").narration, expected);
        let ids: Vec<&str> = expected.annotations.iter().map(|a| a.id.as_str()).collect();
        assert!(ids.iter().filter(|raw| raw.len() == "dup-".len() + 16).count() == 2, "{ids:?}");
    }

    #[test]
    fn test_merge_narration_rekeyed_id_fits_the_id_limit() {
        let long = "x".repeat(MAX_ID_LEN);
        let result = merged(
            None,
            &annotations_only(vec![annotation(&long, "one", 1)]),
            &annotations_only(vec![annotation(&long, "two", 2)]),
        );
        let lengths: Vec<usize> = result.narration.annotations.iter().map(|a| a.id.as_str().len()).collect();
        assert_eq!(lengths, [MAX_ID_LEN, MAX_ID_LEN]);
    }

    #[test]
    fn test_merge_narration_description_table() {
        let base = description("base", "ann", 1);
        let theirs_text = description("theirs", "bob", 5);
        let ours_text = description("ours", "cy", 7);
        type Case =
            (&'static str, Option<Description>, Option<Description>, Option<Description>, Option<Description>, bool);
        let cases: Vec<Case> = vec![
            ("neither changed", Some(base.clone()), Some(base.clone()), Some(base.clone()), Some(base.clone()), false),
            (
                "only theirs changed",
                Some(base.clone()),
                Some(base.clone()),
                Some(theirs_text.clone()),
                Some(theirs_text.clone()),
                false,
            ),
            (
                "only ours changed",
                Some(base.clone()),
                Some(ours_text.clone()),
                Some(base.clone()),
                Some(ours_text.clone()),
                false,
            ),
            (
                "both changed, newer wins",
                Some(base.clone()),
                Some(ours_text.clone()),
                Some(theirs_text.clone()),
                Some(ours_text.clone()),
                true,
            ),
            ("cleared on one side only", Some(base.clone()), None, Some(base.clone()), None, false),
            (
                "cleared on one, rewritten on other",
                Some(base.clone()),
                None,
                Some(theirs_text.clone()),
                Some(theirs_text.clone()),
                false,
            ),
            ("cleared on neither", None, None, None, None, false),
            (
                "added on both without a base",
                None,
                Some(ours_text.clone()),
                Some(theirs_text.clone()),
                Some(ours_text.clone()),
                true,
            ),
        ];
        for (name, base, ours, theirs, expected, superseded) in cases {
            let base = narration(base, vec![]);
            let result = merged(Some(&base), &narration(ours, vec![]), &narration(theirs, vec![]));
            assert_eq!(result.narration.description, expected, "{name}");
            assert_eq!(result.notes.len(), usize::from(superseded), "{name}: {:?}", result.notes);
        }
    }

    #[test]
    fn test_merge_narration_superseded_note_names_both_authors() {
        let base = narration(Some(description("base", "ann", 1)), vec![]);
        let ours = narration(Some(description("ours", "cy", 7)), vec![]);
        let theirs = narration(Some(description("theirs", "bob", 5)), vec![]);
        let result = merged(Some(&base), &ours, &theirs);
        assert_eq!(
            result.notes,
            vec![MergeNote::DescriptionSuperseded {
                kept_author: "cy".to_owned(),
                superseded_author: "bob".to_owned(),
                superseded_updated_at: 5
            }]
        );
        assert!(result.notes[0].to_string().contains("bob"));
    }

    #[test]
    fn test_merge_narration_equal_description_stamps_break_ties_on_text() {
        let base = narration(Some(description("base", "ann", 1)), vec![]);
        let ours = narration(Some(description("aaa", "cy", 5)), vec![]);
        let theirs = narration(Some(description("bbb", "cy", 5)), vec![]);
        let result = merged(Some(&base), &ours, &theirs);
        assert_eq!(result.narration.description.map(|d| d.text), Some("bbb".to_owned()));
    }

    /// xorshift64 with a fixed seed: the same narrations on every run and platform.
    struct Prng(u64);

    impl Prng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: u64) -> u64 {
            self.next() % bound
        }
    }

    fn random_annotations(rng: &mut Prng) -> Vec<Annotation> {
        // "d-<digest>" is the first re-key of the "d" annotation with text "x" created at 1, so
        // the pool also meets re-keyed ids.
        let rekeyed = rekeyed_id(&id("d"), &annotation("d", "x", 1), 0).expect("fits");
        let ids = ["a", "b", "c", "d", rekeyed.as_str()];
        const TEXTS: [&str; 2] = ["x", "y"];
        const STATUSES: [AnnotationStatus; 3] =
            [AnnotationStatus::Open, AnnotationStatus::Resolved, AnnotationStatus::Dismissed];
        const AUTHORS: [&str; 2] = ["bob", "cy"];
        let mut annotations = Vec::new();
        for raw in ids {
            if rng.below(2) == 0 {
                continue;
            }
            let created_at = 1 + rng.below(2);
            let base = annotation(raw, TEXTS[rng.below(2) as usize], created_at);
            let status = STATUSES[rng.below(3) as usize];
            if status == AnnotationStatus::Open {
                annotations.push(base);
            } else {
                annotations.push(moved(base, status, AUTHORS[rng.below(2) as usize], created_at + rng.below(3)));
            }
        }
        annotations
    }

    fn random_description(rng: &mut Prng) -> Option<Description> {
        (rng.below(4) != 0)
            .then(|| description(["p", "q"][rng.below(2) as usize], ["bob", "cy"][rng.below(2) as usize], rng.below(3)))
    }

    #[test]
    fn test_merge_narration_random_orders_agree() {
        let mut rng = Prng(0x9E37_79B9_7F4A_7C15);
        for round in 0..400 {
            let base = narration(random_description(&mut rng), vec![]);
            let sides: Vec<Narration> = (0..3)
                .map(|_| {
                    let description =
                        if rng.below(2) == 0 { base.description.clone() } else { random_description(&mut rng) };
                    narration(description, random_annotations(&mut rng))
                })
                .collect();
            let fold = |order: [usize; 3]| {
                let mut acc = sides[order[0]].clone();
                for next in &order[1..] {
                    acc = merge_narration(Some(&base), &acc, &sides[*next]).expect("ids resolve").narration;
                }
                acc
            };
            let expected = fold([0, 1, 2]);
            for order in [[0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]] {
                assert_eq!(fold(order), expected, "round {round}, order {order:?}");
            }
            let rest = merge_narration(Some(&base), &sides[1], &sides[2]).expect("ids resolve").narration;
            let regrouped = merge_narration(Some(&base), &sides[0], &rest).expect("ids resolve");
            assert_eq!(regrouped.narration, expected, "round {round}: grouping");
        }
    }

    #[test]
    fn test_merge_narration_random_merges_are_commutative_and_idempotent() {
        let mut rng = Prng(0xC0FF_EE15_BADD_CAFE);
        for round in 0..300 {
            let base = narration(random_description(&mut rng), vec![]);
            let side = |rng: &mut Prng| {
                let description = if rng.below(2) == 0 { base.description.clone() } else { random_description(rng) };
                narration(description, random_annotations(rng))
            };
            let (a, b) = (side(&mut rng), side(&mut rng));
            let forward = merge_narration(Some(&base), &a, &b).expect("ids resolve");
            let backward = merge_narration(Some(&base), &b, &a).expect("ids resolve");
            assert_eq!(forward, backward, "round {round}: order");
            let result = forward.narration;
            for (name, other) in [("a", &a), ("b", &b), ("itself", &result)] {
                let again = merge_narration(Some(&base), &result, other).expect("ids resolve");
                assert_eq!(again.narration, result, "round {round}: merging again with {name}");
            }
        }
    }
}
