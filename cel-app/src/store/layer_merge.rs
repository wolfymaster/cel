//! Combining two records of one layer that both sides advanced.

use std::cmp::Ordering;
use std::fmt;

use crate::config::NarrationLimits;
use cel_core::Id;

use crate::branches::{LinkedBranch, MAX_BRANCHES};
use crate::narration::{IdCollisionUnresolved, MergeNote, merge_narration, three_way};

use super::layers::{LayerOrigin, LayerRecord, STORED_ANNOTATIONS_MAX, record_to_json};

/// Why two diverged records of one layer cannot be combined without a person choosing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unmergeable {
    NameDiffers,
    OriginDiffers,
    StateChangedOnBothSides,
    /// A draft's changes are its author's work, not derived data, so neither side may win.
    ChangesChangedOnBothSides,
    TooManyBranches {
        count: usize,
        limit: usize,
    },
    /// Re-keying a colliding annotation never found a free id.
    IdCollisionUnresolved {
        id: Id,
    },
    /// The merged record would exceed `STORED_ANNOTATIONS_MAX` and could not be read back.
    TooManyAnnotations {
        count: usize,
        limit: usize,
    },
}

impl fmt::Display for Unmergeable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NameDiffers => f.write_str("the records name different layers"),
            Self::OriginDiffers => f.write_str("one side is a branch layer and the other a draft"),
            Self::StateChangedOnBothSides => f.write_str("both sides moved the lifecycle state to different values"),
            Self::ChangesChangedOnBothSides => f.write_str("both sides edited the draft's changes"),
            Self::IdCollisionUnresolved { id } => {
                write!(f, "two annotations share the id {} and it could not be made unique", id.as_str())
            }
            Self::TooManyBranches { count, limit } => {
                write!(f, "{count} linked branches would exceed the limit of {limit}")
            }
            Self::TooManyAnnotations { count, limit } => {
                write!(f, "{count} annotations would exceed the stored limit of {limit}")
            }
        }
    }
}

/// What `merge_records` made of two diverged records. Notes are what the narration merge decided,
/// whichever way the records come out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RecordMerge {
    /// The fetched record already holds the whole result, so the local ref can move to it.
    TakeTheirs {
        notes: Vec<MergeNote>,
    },
    /// The local record already holds the whole result, so it stays as it is, without a version
    /// bump; the histories still have to be joined for it to be sendable.
    KeepOurs {
        notes: Vec<MergeNote>,
    },
    /// Boxed: a record is far larger than a refusal.
    Merged {
        record: Box<LayerRecord>,
        notes: Vec<MergeNote>,
    },
    Unmergeable {
        reason: Unmergeable,
    },
}

/// The side whose record was updated last; equal stamps fall back to the text each would store, so
/// the choice is the same whichever side is `ours`.
fn newer_side<'a>(ours: &'a LayerRecord, theirs: &'a LayerRecord) -> &'a LayerRecord {
    match ours.updated_at.cmp(&theirs.updated_at) {
        Ordering::Greater => ours,
        Ordering::Less => theirs,
        Ordering::Equal => {
            let text = |record: &LayerRecord| record_to_json(record).ok();
            if text(ours) >= text(theirs) { ours } else { theirs }
        }
    }
}

/// The branches of both sides, each merged on its own: one side's link or unlink since `base` holds,
/// an unlink also when the other side only looked at the branch again, and of a branch both sides saw
/// differently the newer side's view, which the next look corrects.
/// Without a `base`, a branch only one side has is kept.
fn merge_branches(
    base: Option<&[LinkedBranch]>,
    ours: &LayerRecord,
    theirs: &LayerRecord,
    newer: &LayerRecord,
) -> Vec<LinkedBranch> {
    let find = |side: &[LinkedBranch], key: &LinkedBranch| {
        side.iter().find(|known| known.is(&key.codebase, &key.branch)).cloned()
    };
    let mut merged: Vec<LinkedBranch> = Vec::new();
    for key in ours.branches.iter().chain(&theirs.branches) {
        if find(&merged, key).is_some() {
            continue;
        }
        let (mine, other) = (find(&ours.branches, key), find(&theirs.branches, key));
        let before = base.map(|base| find(base, key));
        let kept = match three_way(before.as_ref(), &mine, &other) {
            Some(kept) => kept.clone(),
            None if before.flatten().is_some() && (mine.is_none() || other.is_none()) => None,
            None => find(&newer.branches, key).or(mine).or(other),
        };
        merged.extend(kept);
    }
    merged.sort();
    merged
}

/// Combines two records of one layer that both moved on from `base` (the last record they share;
/// `None` when unknown, which makes every difference in state, changes and spec a change on both
/// sides, and reads the narration as having had none).
///
/// The merge is commutative and never lowers a version. A side is taken as it is only when it holds
/// the whole result (compared without `version`) and its `version` is strictly above the other's, or
/// when both records are identical; any other merge is a new write and gets `version` one past the
/// larger input, so the result is accepted on top of either side and a writer holding either older
/// version is refused. `created_at` is the earlier, `updated_at` the later.
///
/// Lifecycle `state` and a draft's `changes` are three-way and refuse when both sides changed them
/// differently. A branch layer's `changes` and the `spec` with its `spec_base` are derived data the
/// watcher recomputes, so the newer side's copy wins. Narration is merged by `merge_narration`;
/// the merge never drops any, and reports `MergeNote::OverLimit` when it ends above
/// `limits.max_annotations_per_layer`.
pub(super) fn merge_records(
    base: Option<&LayerRecord>,
    ours: &LayerRecord,
    theirs: &LayerRecord,
    limits: &NarrationLimits,
) -> RecordMerge {
    let unmergeable = |reason| RecordMerge::Unmergeable { reason };
    if ours.name != theirs.name {
        return unmergeable(Unmergeable::NameDiffers);
    }
    if ours.origin != theirs.origin {
        return unmergeable(Unmergeable::OriginDiffers);
    }
    let Some(&state) = three_way(base.map(|b| &b.state), &ours.state, &theirs.state) else {
        return unmergeable(Unmergeable::StateChangedOnBothSides);
    };
    let newer = newer_side(ours, theirs);
    let changes = match three_way(base.map(|b| &b.changes), &ours.changes, &theirs.changes) {
        Some(changes) => changes.clone(),
        None if ours.origin == LayerOrigin::Branch => newer.changes.clone(),
        None => return unmergeable(Unmergeable::ChangesChangedOnBothSides),
    };
    let spec_of = |record: &LayerRecord| (record.spec.clone(), record.spec_base.clone());
    let (ours_spec, theirs_spec, base_spec) = (spec_of(ours), spec_of(theirs), base.map(spec_of));
    let (spec, spec_base) =
        three_way(base_spec.as_ref(), &ours_spec, &theirs_spec).cloned().unwrap_or_else(|| spec_of(newer));

    let branches = merge_branches(base.map(|b| b.branches.as_slice()), ours, theirs, newer);
    if branches.len() > MAX_BRANCHES {
        return unmergeable(Unmergeable::TooManyBranches { count: branches.len(), limit: MAX_BRANCHES });
    }

    let pushed = three_way(base.map(|b| &b.pushed), &ours.pushed, &theirs.pushed).unwrap_or(&newer.pushed).clone();

    let base_narration = base.map(|b| &b.narration);
    let narration = match merge_narration(base_narration, &ours.narration, &theirs.narration) {
        Ok(narration) => narration,
        Err(IdCollisionUnresolved { id }) => return unmergeable(Unmergeable::IdCollisionUnresolved { id }),
    };
    let mut notes = narration.notes;
    let count = narration.narration.annotations.len();
    if count > STORED_ANNOTATIONS_MAX {
        return unmergeable(Unmergeable::TooManyAnnotations { count, limit: STORED_ANNOTATIONS_MAX });
    }
    if count > limits.max_annotations_per_layer {
        notes.push(MergeNote::OverLimit { count, limit: limits.max_annotations_per_layer });
        notes.sort();
    }

    let merged = LayerRecord {
        name: ours.name.clone(),
        origin: ours.origin,
        state,
        changes,
        spec,
        spec_base,
        created_at: ours.created_at.min(theirs.created_at),
        updated_at: ours.updated_at.max(theirs.updated_at),
        narration: narration.narration,
        branches,
        pushed,
        version: ours.version.max(theirs.version),
    };
    let holds = |side: &LayerRecord| LayerRecord { version: side.version, ..merged.clone() } == *side;
    match (holds(ours), holds(theirs)) {
        (true, _) if ours.version > theirs.version => RecordMerge::KeepOurs { notes },
        (_, true) if theirs.version > ours.version || ours == theirs => RecordMerge::TakeTheirs { notes },
        _ => {
            let version = merged.version + 1;
            RecordMerge::Merged { record: Box::new(LayerRecord { version, ..merged }), notes }
        }
    }
}

#[cfg(test)]
mod tests {
    use cel_core::{Change, ChangeKind, Diff, Id, Ref};

    use super::super::layers::record_from_files;
    use super::*;
    use crate::narration::{
        Anchor, Annotation, AnnotationKind, AnnotationSeverity, AnnotationStatus, Description, MAX_REKEY_ATTEMPTS,
        Narration, rekeyed_id,
    };
    use crate::push_layer::PushedLayer;
    use cel_core::LifecycleState;

    fn limits() -> NarrationLimits {
        NarrationLimits::default()
    }

    fn record(origin: LayerOrigin) -> LayerRecord {
        LayerRecord {
            name: "plan".to_owned(),
            origin,
            state: LifecycleState::Drafting,
            changes: Diff::new(),
            spec: None,
            spec_base: None,
            created_at: 10,
            updated_at: 20,
            narration: Narration::default(),
            branches: Vec::new(),
            pushed: None,
            version: 3,
        }
    }

    fn removing(edge: &str) -> Diff {
        let mut changes = Diff::new();
        changes.insert(Ref::Edge(Id::new(edge).expect("id")), Change { kind: ChangeKind::Removed, after: None });
        changes
    }

    fn annotation(raw_id: &str, created_at: u64) -> Annotation {
        Annotation {
            id: Id::new(raw_id).expect("id"),
            anchor: Anchor::Layer,
            kind: AnnotationKind::Note,
            severity: AnnotationSeverity::Info,
            status: AnnotationStatus::Open,
            status_by: None,
            text: format!("text {raw_id}"),
            author: "ann".to_owned(),
            created_at,
            updated_at: created_at,
        }
    }

    /// The record a merge leaves behind, whichever of the two it is.
    fn resolved(merge: RecordMerge, ours: &LayerRecord, theirs: &LayerRecord) -> (LayerRecord, Vec<MergeNote>) {
        match merge {
            RecordMerge::Merged { record, notes } => (*record, notes),
            RecordMerge::TakeTheirs { notes } => (theirs.clone(), notes),
            RecordMerge::KeepOurs { notes } => (ours.clone(), notes),
            RecordMerge::Unmergeable { reason } => panic!("expected a merge, got: {reason}"),
        }
    }

    fn merged(base: Option<&LayerRecord>, ours: &LayerRecord, theirs: &LayerRecord) -> (LayerRecord, Vec<MergeNote>) {
        let forward = resolved(merge_records(base, ours, theirs, &limits()), ours, theirs);
        let backward = resolved(merge_records(base, theirs, ours, &limits()), theirs, ours);
        assert_eq!(forward, backward, "merge must not depend on which side is ours");
        forward
    }

    fn refused(base: Option<&LayerRecord>, ours: &LayerRecord, theirs: &LayerRecord) -> Unmergeable {
        let forward = merge_records(base, ours, theirs, &limits());
        assert_eq!(forward, merge_records(base, theirs, ours, &limits()));
        match forward {
            RecordMerge::Unmergeable { reason } => reason,
            _ => panic!("expected a refusal"),
        }
    }

    #[test]
    fn test_merge_records_structure_unchanged_combines_narration_and_bumps_version() {
        let base = record(LayerOrigin::Draft);
        let mut ours = base.clone();
        ours.narration.annotations.push(annotation("a", 1));
        ours.version = 5;
        let mut theirs = base.clone();
        theirs.narration.annotations.push(annotation("b", 2));
        theirs.version = 4;
        theirs.created_at = 8;
        theirs.updated_at = 30;
        let (record, notes) = merged(Some(&base), &ours, &theirs);
        assert_eq!(record.narration.annotations.len(), 2);
        assert_eq!((record.created_at, record.updated_at, record.version), (8, 30, 6));
        assert!(notes.is_empty());
    }

    #[test]
    fn test_merge_records_identical_sides_keep_the_larger_version() {
        let ours = record(LayerOrigin::Draft);
        let mut theirs = ours.clone();
        theirs.version = 9;
        let (record, _) = merged(None, &ours, &theirs);
        assert_eq!(record, theirs);
    }

    #[test]
    fn test_merge_records_when_one_side_holds_the_result_it_is_kept_without_a_new_write() {
        let base = record(LayerOrigin::Draft);
        let mut ours = base.clone();
        ours.narration.annotations.push(annotation("a", 1));
        let mut theirs = base.clone();
        theirs.narration.annotations.push(annotation("b", 2));
        let (first, _) = merged(Some(&base), &ours, &theirs);
        assert_eq!(merge_records(Some(&base), &first, &ours, &limits()), RecordMerge::KeepOurs { notes: Vec::new() });
        assert_eq!(merge_records(Some(&base), &ours, &first, &limits()), RecordMerge::TakeTheirs { notes: Vec::new() });
        let (again, _) = merged(Some(&base), &first, &ours);
        assert_eq!(again, first, "no version bump");
    }

    #[test]
    fn test_merge_records_never_lowers_the_version() {
        let base = LayerRecord { version: 2, ..record(LayerOrigin::Branch) };
        let mine = |version, updated_at| LayerRecord { changes: removing("e1"), version, updated_at, ..base.clone() };
        let theirs_changes =
            |version, updated_at| LayerRecord { changes: removing("e2"), version, updated_at, ..base.clone() };
        // The newer side's recomputed changes win, so the result equals ours when ours is newer
        // and theirs when theirs is.
        for (name, ours, theirs) in [
            ("ours holds, lower", mine(3, 50), theirs_changes(6, 30)),
            ("ours holds, equal", mine(4, 50), theirs_changes(4, 30)),
            ("ours holds, higher", mine(6, 50), theirs_changes(3, 30)),
            ("theirs holds, lower", mine(3, 30), theirs_changes(6, 50)),
            ("theirs holds, equal", mine(4, 30), theirs_changes(4, 50)),
            ("theirs holds, higher", mine(6, 30), theirs_changes(3, 50)),
        ] {
            let (result, _) = merged(Some(&base), &ours, &theirs);
            let highest = ours.version.max(theirs.version);
            assert!(result.version >= highest, "{name}: lowered to {}", result.version);
            if result != ours && result != theirs {
                assert!(result.version > highest, "{name}: new content without a bump");
            }
        }
        let (lowered, _) = merged(Some(&base), &mine(3, 50), &theirs_changes(6, 30));
        assert_eq!(lowered.version, 7, "equal content at a lower version must not win");
    }

    #[test]
    fn test_merge_records_id_collision_refusal_names_the_id() {
        let first = annotation("dup", 1);
        let mut second = annotation("dup", 3);
        second.text = "other".to_owned();
        let mut ours = record(LayerOrigin::Draft);
        ours.narration.annotations.push(first);
        for attempt in 0..=MAX_REKEY_ATTEMPTS {
            let taken = rekeyed_id(&first_id(), &second, attempt).expect("fits");
            ours.narration.annotations.push(annotation(taken.as_str(), 2));
        }
        let mut theirs = record(LayerOrigin::Draft);
        theirs.narration.annotations.push(second);
        let reason = refused(None, &ours, &theirs);
        assert_eq!(reason, Unmergeable::IdCollisionUnresolved { id: first_id() });
        assert!(reason.to_string().contains("dup"), "{reason}");
    }

    fn first_id() -> Id {
        Id::new("dup").expect("id")
    }

    #[test]
    fn test_merge_records_is_idempotent_on_its_result() {
        let base = record(LayerOrigin::Draft);
        let mut ours = base.clone();
        ours.narration.annotations.push(annotation("a", 1));
        let mut theirs = base.clone();
        theirs.narration.annotations.push(annotation("b", 2));
        let (first, _) = merged(Some(&base), &ours, &theirs);
        let (again, _) = merged(Some(&base), &first, &ours);
        assert_eq!(again, first);
    }

    #[test]
    fn test_merge_records_state_table() {
        let base = record(LayerOrigin::Draft);
        let with = |state| LayerRecord { state, ..base.clone() };
        let proposed = with(LifecycleState::Proposed);
        let approved = with(LifecycleState::Approved);
        assert_eq!(merged(Some(&base), &proposed, &base).0.state, LifecycleState::Proposed);
        assert_eq!(merged(Some(&base), &proposed, &proposed).0.state, LifecycleState::Proposed);
        assert_eq!(refused(Some(&base), &proposed, &approved), Unmergeable::StateChangedOnBothSides);
        assert_eq!(refused(None, &proposed, &approved), Unmergeable::StateChangedOnBothSides);
    }

    #[test]
    fn test_merge_records_refuses_other_names_and_origins() {
        let draft = record(LayerOrigin::Draft);
        let branch = record(LayerOrigin::Branch);
        assert_eq!(refused(None, &draft, &branch), Unmergeable::OriginDiffers);
        let other = LayerRecord { name: "other".to_owned(), ..draft.clone() };
        assert_eq!(refused(None, &draft, &other), Unmergeable::NameDiffers);
    }

    #[test]
    fn test_merge_records_branch_changes_on_both_sides_take_the_newer() {
        let base = record(LayerOrigin::Branch);
        let older = LayerRecord { changes: removing("e1"), updated_at: 21, ..base.clone() };
        let newer = LayerRecord { changes: removing("e2"), updated_at: 22, ..base.clone() };
        assert_eq!(merged(Some(&base), &older, &newer).0.changes, removing("e2"));
        let tied = LayerRecord { changes: removing("e3"), updated_at: 21, ..base.clone() };
        let first = merged(Some(&base), &older, &tied).0.changes;
        assert!(first == removing("e1") || first == removing("e3"));
    }

    #[test]
    fn test_merge_records_draft_changes_on_both_sides_are_refused() {
        let base = record(LayerOrigin::Draft);
        let ours = LayerRecord { changes: removing("e1"), ..base.clone() };
        let theirs = LayerRecord { changes: removing("e2"), ..base.clone() };
        assert_eq!(refused(Some(&base), &ours, &theirs), Unmergeable::ChangesChangedOnBothSides);
        assert_eq!(merged(Some(&base), &ours, &base).0.changes, removing("e1"));
    }

    #[test]
    fn test_merge_records_spec_changed_on_both_sides_takes_the_newer_pair() {
        let base = record(LayerOrigin::Draft);
        let ours = LayerRecord {
            spec: Some("ours".to_owned()),
            spec_base: Some("b1".to_owned()),
            updated_at: 21,
            ..base.clone()
        };
        let theirs = LayerRecord {
            spec: Some("theirs".to_owned()),
            spec_base: Some("b2".to_owned()),
            updated_at: 22,
            ..base.clone()
        };
        let (record, _) = merged(Some(&base), &ours, &theirs);
        assert_eq!((record.spec.as_deref(), record.spec_base.as_deref()), (Some("theirs"), Some("b2")));
        let (kept, _) = merged(Some(&base), &ours, &base);
        assert_eq!(kept.spec.as_deref(), Some("ours"));
    }

    fn with_annotations(count: usize) -> LayerRecord {
        let mut record = record(LayerOrigin::Draft);
        record.narration.annotations = (0..count).map(|n| annotation(&format!("a{n}"), 1)).collect();
        record
    }

    #[test]
    fn test_merge_records_over_the_agent_limit_still_merges_with_a_note() {
        let limits = NarrationLimits { max_annotations_per_layer: 2, ..NarrationLimits::default() };
        let ours = with_annotations(2);
        let mut theirs = record(LayerOrigin::Draft);
        theirs.narration.annotations.push(annotation("z", 2));
        let RecordMerge::Merged { record, notes } = merge_records(None, &ours, &theirs, &limits) else {
            panic!("expected a merge");
        };
        assert_eq!(record.narration.annotations.len(), 3);
        assert_eq!(notes, vec![MergeNote::OverLimit { count: 3, limit: 2 }]);
    }

    #[test]
    fn test_merge_records_over_the_stored_limit_is_refused() {
        let ours = with_annotations(STORED_ANNOTATIONS_MAX);
        let mut theirs = record(LayerOrigin::Draft);
        theirs.narration.annotations.push(annotation("z", 2));
        assert_eq!(
            refused(None, &ours, &theirs),
            Unmergeable::TooManyAnnotations { count: STORED_ANNOTATIONS_MAX + 1, limit: STORED_ANNOTATIONS_MAX }
        );
    }

    #[test]
    fn test_merge_records_result_round_trips_through_the_stored_form() {
        let mut ours = record(LayerOrigin::Draft);
        ours.narration.annotations.push(annotation("dup", 1));
        ours.narration.description = Some(Description {
            text: "mine".to_owned(),
            author: "ann".to_owned(),
            updated_at: 4,
            changes_digest: "xxh3:0".to_owned(),
        });
        let mut theirs = record(LayerOrigin::Draft);
        let mut clash = annotation("dup", 2);
        clash.text = "other".to_owned();
        theirs.narration.annotations.push(clash);
        let (record, _) = merged(None, &ours, &theirs);
        let json = record_to_json(&record).expect("encode");
        let back = record_from_files(&record.name, json.as_bytes(), None).expect("decode");
        assert_eq!(back, record);
        assert_eq!(back.narration.annotations.len(), 2);
    }

    #[test]
    fn test_merge_records_without_narration_stays_a_version_1_record() {
        let ours = LayerRecord { state: LifecycleState::Proposed, ..record(LayerOrigin::Draft) };
        let (record, _) = merged(Some(&record(LayerOrigin::Draft)), &ours, &record(LayerOrigin::Draft));
        let json = record_to_json(&record).expect("encode");
        assert!(json.contains("\"version\": 1,"), "{json}");
    }

    struct Prng(u64);

    impl Prng {
        fn below(&mut self, bound: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % bound
        }
    }

    fn random_side(rng: &mut Prng, base: &LayerRecord) -> LayerRecord {
        const STATES: [LifecycleState; 3] =
            [LifecycleState::Drafting, LifecycleState::Proposed, LifecycleState::Approved];
        let mut side = base.clone();
        side.version = 3 + rng.below(3);
        side.updated_at = 20 + rng.below(3);
        if rng.below(4) == 0 {
            side.state = STATES[rng.below(3) as usize];
        }
        if rng.below(4) == 0 {
            side.changes = removing(["e1", "e2"][rng.below(2) as usize]);
        }
        for raw in ["a", "b", "c"] {
            if rng.below(2) == 0 {
                let mut annotation = annotation(raw, 1 + rng.below(2));
                annotation.text = ["x", "y"][rng.below(2) as usize].to_owned();
                side.narration.annotations.push(annotation);
            }
        }
        side
    }

    fn outcome(merge: RecordMerge, ours: &LayerRecord, theirs: &LayerRecord) -> Result<LayerRecord, Unmergeable> {
        match merge {
            RecordMerge::Unmergeable { reason } => Err(reason),
            other => Ok(resolved(other, ours, theirs).0),
        }
    }

    #[test]
    fn test_merge_records_random_merges_are_commutative_and_idempotent() {
        let mut rng = Prng(0xDEAD_BEEF_F00D_1234);
        for round in 0..300 {
            let origin = if rng.below(2) == 0 { LayerOrigin::Draft } else { LayerOrigin::Branch };
            let base = record(origin);
            let (a, b) = (random_side(&mut rng, &base), random_side(&mut rng, &base));
            let forward = outcome(merge_records(Some(&base), &a, &b, &limits()), &a, &b);
            let backward = outcome(merge_records(Some(&base), &b, &a, &limits()), &b, &a);
            assert_eq!(forward, backward, "round {round}: order");
            let Ok(result) = forward else {
                continue;
            };
            let highest = a.version.max(b.version);
            assert!(result.version >= highest, "round {round}: version lowered");
            if result != a && result != b {
                assert!(result.version > highest, "round {round}: new content without a bump");
            }
            for other in [&a, &b] {
                let ours_again = merge_records(Some(&base), &result, other, &limits());
                assert!(!matches!(ours_again, RecordMerge::Merged { .. }), "round {round}: bumped again");
                assert_eq!(outcome(ours_again, &result, other), Ok(result.clone()), "round {round}: ours");
                let theirs_again = merge_records(Some(&base), other, &result, &limits());
                assert!(!matches!(theirs_again, RecordMerge::Merged { .. }), "round {round}: bumped again");
                assert_eq!(outcome(theirs_again, other, &result), Ok(result.clone()), "round {round}: theirs");
            }
        }
    }

    #[test]
    fn test_merge_records_keeps_the_side_that_pushed() {
        let with = |branch: Option<&str>, updated_at| LayerRecord {
            pushed: branch.map(|branch| PushedLayer {
                branch: branch.to_owned(),
                link: None,
                sent: Diff::default(),
                replaced: Diff::default(),
            }),
            updated_at,
            ..record(LayerOrigin::Draft)
        };
        let (base, one, later) = (with(None, 1), with(Some("one"), 2), with(Some("later"), 3));
        for (ours, theirs, kept) in [(&one, &with(None, 9), &one), (&one, &later, &later), (&later, &one, &later)] {
            let merged = match merge_records(Some(&base), ours, theirs, &NarrationLimits::default()) {
                RecordMerge::Merged { record, .. } => record.pushed,
                RecordMerge::KeepOurs { .. } => ours.pushed.clone(),
                RecordMerge::TakeTheirs { .. } => theirs.pushed.clone(),
                other => panic!("{other:?}"),
            };
            assert_eq!(merged, kept.pushed);
        }
    }

    #[test]
    fn test_merge_records_merges_each_branch_on_its_own() {
        let at = |codebase: &str, commit: &str| LinkedBranch {
            codebase: codebase.to_owned(),
            branch: "feat".to_owned(),
            commit: commit.repeat(40),
            merged: false,
        };
        let with = |branches: &[LinkedBranch], updated_at| LayerRecord {
            branches: branches.to_vec(),
            updated_at,
            ..record(LayerOrigin::Draft)
        };
        let (api, api_later, web) = (at("api", "1"), at("api", "2"), at("web", "3"));
        let (one, later, two) = ([api.clone()], [api_later], [web.clone()]);
        let both = [api, web];
        type Side<'a> = &'a [LinkedBranch];
        let cases: [(&str, Option<Side<'_>>, Side<'_>, Side<'_>, Side<'_>); 5] = [
            ("each side links one", Some(&[]), &one, &two, &both),
            ("one side unlinks", Some(&both), &two, &both, &two),
            ("unlinked while looked at again", Some(&one), &[], &later, &[]),
            ("both looked", Some(&[]), &one, &later, &later),
            ("no shared record", None, &[], &two, &two),
        ];
        for (name, base, ours, theirs, expected) in cases {
            let base = base.map(|branches| with(branches, 1));
            for (left, right) in [(with(ours, 20), with(theirs, 30)), (with(theirs, 30), with(ours, 20))] {
                let merged = match merge_records(base.as_ref(), &left, &right, &limits()) {
                    RecordMerge::Merged { record, .. } => record.branches,
                    other => panic!("{name}: {other:?}"),
                };
                assert_eq!(merged, expected, "{name}");
            }
        }
    }
}
