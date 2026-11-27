use canvas_core::Id;
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::hashing::{HASH_SCHEME, hash64};
use crate::idmap::{ElementKey, IdMap, IdSource};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewKind {
    /// A module or symbol carried under a new key because its content survived. Reconciliation
    /// already carried the id; rejecting gives the new key a fresh one.
    ProbableRename,
    /// A new module whose symbols mostly came from a surviving one. It already has a fresh id;
    /// the decision records the human's confirmation and changes no id.
    Split,
    /// A vanished module whose symbols went to one place. Its id is already retired; the
    /// decision records the confirmation and changes no id.
    Merge,
    /// Several old elements share the new element's body; nothing was carried. Accepting
    /// picks one candidate and hands its id to the new key.
    Ambiguous,
}

impl ReviewKind {
    fn tag(self) -> &'static str {
        match self {
            Self::ProbableRename => "rename",
            Self::Split => "split",
            Self::Merge => "merge",
            Self::Ambiguous => "ambiguous",
        }
    }
}

/// An old element that might be the ancestor of the item's `to` key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub from: ElementKey,
    pub id: Id,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// Confirm the proposal; `candidate` indexes `ReviewItem::candidates`.
    Accept {
        candidate: usize,
    },
    Reject,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewItem {
    /// Stable across runs: derived from kind, `to` and candidate keys, so the same proposal
    /// always has the same id. Carries the hash scheme version (`rename-v1-...`).
    pub id: String,
    pub kind: ReviewKind,
    pub to: ElementKey,
    pub candidates: Vec<Candidate>,
    /// Confidence 0..=100 of the best candidate; `reconcile` orders its queue by it, highest first.
    pub score: u8,
    pub decision: Option<Decision>,
}

impl ReviewItem {
    pub fn new(kind: ReviewKind, to: ElementKey, candidates: Vec<Candidate>, score: u8) -> Self {
        let mut material = to.to_string();
        for c in &candidates {
            material.push('\0');
            material.push_str(&c.from.to_string());
        }
        let hash = hash64(material.as_bytes());
        let id = format!("{}-v{HASH_SCHEME}-{hash:016x}", kind.tag());
        Self { id, kind, to, candidates, score, decision: None }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewQueue {
    pub items: Vec<ReviewItem>,
}

impl ReviewQueue {
    pub fn get(&self, id: &str) -> Option<&ReviewItem> {
        self.items.iter().find(|item| item.id == id)
    }

    pub fn pending(&self) -> impl Iterator<Item = &ReviewItem> {
        self.items.iter().filter(|item| item.decision.is_none())
    }

    /// Adds items whose id is not queued yet, so re-reconciling never duplicates a proposal or
    /// resets a decision. An id that is queued for a different proposal is a hash collision and
    /// fails the whole call before anything is added.
    pub fn absorb(&mut self, incoming: ReviewQueue) -> Result<(), Error> {
        for item in &incoming.items {
            if let Some(held) = self.get(&item.id)
                && (held.kind, &held.to, &held.candidates) != (item.kind, &item.to, &item.candidates)
            {
                return Err(Error::ReviewIdCollision(item.id.clone()));
            }
        }
        for item in incoming.items {
            if self.get(&item.id).is_none() {
                self.items.push(item);
            }
        }
        Ok(())
    }
}

/// Applies a decision to the id map and marks the item decided. Nothing changes when it fails.
pub fn apply_decision(
    queue: &mut ReviewQueue,
    ids: &mut IdMap,
    item_id: &str,
    decision: Decision,
    source: &mut dyn IdSource,
) -> Result<(), Error> {
    let index = queue
        .items
        .iter()
        .position(|item| item.id == item_id)
        .ok_or_else(|| Error::UnknownReviewItem(item_id.to_string()))?;
    let item = &queue.items[index];
    if item.decision.is_some() {
        return Err(Error::AlreadyDecided(item.id.clone()));
    }
    match (item.kind, decision) {
        (ReviewKind::Ambiguous, Decision::Accept { candidate }) => {
            let chosen = item
                .candidates
                .get(candidate)
                .ok_or_else(|| Error::BadCandidate { item: item.id.clone(), index: candidate })?;
            if let Some(holder) = ids.key_of(&chosen.id).filter(|holder| **holder != item.to) {
                return Err(Error::CandidateTaken {
                    item: item.id.clone(),
                    id: chosen.id.to_string(),
                    holder: holder.clone(),
                });
            }
            ids.insert(item.to.clone(), chosen.id.clone());
        }
        (ReviewKind::ProbableRename, Decision::Reject) => {
            let carried =
                item.candidates.first().ok_or_else(|| Error::BadCandidate { item: item.id.clone(), index: 0 })?;
            if ids.get(&item.to) != Some(&carried.id) {
                return Err(Error::StaleItem { item: item.id.clone(), key: item.to.clone() });
            }
            ids.insert(item.to.clone(), source.next_id()?);
        }
        (_, Decision::Accept { candidate }) if candidate >= item.candidates.len() => {
            return Err(Error::BadCandidate { item: item.id.clone(), index: candidate });
        }
        _ => {}
    }
    queue.items[index].decision = Some(decision);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::idmap::CounterIds;

    fn id(raw: &str) -> Id {
        Id::new(raw).unwrap()
    }

    fn key(raw: &str) -> ElementKey {
        raw.parse().unwrap()
    }

    fn candidate(from: &str, raw_id: &str) -> Candidate {
        Candidate { from: key(from), id: id(raw_id) }
    }

    fn queue_of(item: ReviewItem) -> ReviewQueue {
        ReviewQueue { items: vec![item] }
    }

    #[test]
    fn test_item_ids_are_stable_and_distinct() {
        let make = |to: &str| ReviewItem::new(ReviewKind::ProbableRename, key(to), vec![candidate("a.ts#x", "n1")], 90);
        assert_eq!(make("b.ts#y").id, make("b.ts#y").id);
        assert_ne!(make("b.ts#y").id, make("b.ts#z").id);
        assert!(make("b.ts#y").id.starts_with("rename-v1-"));
    }

    #[test]
    fn test_accepting_a_rename_changes_nothing() {
        let item = ReviewItem::new(ReviewKind::ProbableRename, key("b.ts#y"), vec![candidate("a.ts#x", "n1")], 90);
        let item_id = item.id.clone();
        let mut queue = queue_of(item);
        let mut ids = IdMap::new();
        ids.insert(key("b.ts#y"), id("n1"));
        let before = ids.clone();
        apply_decision(
            &mut queue,
            &mut ids,
            &item_id,
            Decision::Accept { candidate: 0 },
            &mut CounterIds::starting_at(9),
        )
        .unwrap();
        assert_eq!(ids, before);
        assert_eq!(queue.items[0].decision, Some(Decision::Accept { candidate: 0 }));
        assert_eq!(queue.pending().count(), 0);
    }

    #[test]
    fn test_rejecting_a_rename_mints_a_fresh_id() {
        let item = ReviewItem::new(ReviewKind::ProbableRename, key("b.ts#y"), vec![candidate("a.ts#x", "n1")], 90);
        let item_id = item.id.clone();
        let mut queue = queue_of(item);
        let mut ids = IdMap::new();
        ids.insert(key("b.ts#y"), id("n1"));
        apply_decision(&mut queue, &mut ids, &item_id, Decision::Reject, &mut CounterIds::starting_at(9)).unwrap();
        assert_eq!(ids.get(&key("b.ts#y")), Some(&id("n9")));
    }

    #[test]
    fn test_accepting_ambiguous_hands_over_the_chosen_id() {
        let item = ReviewItem::new(
            ReviewKind::Ambiguous,
            key("c.ts#z"),
            vec![candidate("a.ts#x", "n1"), candidate("b.ts#y", "n2")],
            50,
        );
        let item_id = item.id.clone();
        let mut queue = queue_of(item);
        let mut ids = IdMap::new();
        ids.insert(key("c.ts#z"), id("n7"));
        apply_decision(
            &mut queue,
            &mut ids,
            &item_id,
            Decision::Accept { candidate: 1 },
            &mut CounterIds::starting_at(9),
        )
        .unwrap();
        assert_eq!(ids.get(&key("c.ts#z")), Some(&id("n2")));
    }

    #[test]
    fn test_decision_failures() {
        let ambiguous = ReviewItem::new(ReviewKind::Ambiguous, key("c.ts#z"), vec![candidate("a.ts#x", "n1")], 100);
        let rename = ReviewItem::new(ReviewKind::ProbableRename, key("b.ts#y"), vec![candidate("a.ts#x", "n1")], 90);
        let (amb_id, ren_id) = (ambiguous.id.clone(), rename.id.clone());
        let fresh = || {
            let mut ids = IdMap::new();
            ids.insert(key("c.ts#z"), id("n7"));
            ids.insert(key("b.ts#y"), id("n8"));
            ids
        };
        let queue = ReviewQueue { items: vec![ambiguous, rename] };
        let mut src = CounterIds::starting_at(9);

        let mut q = queue.clone();
        let mut ids = fresh();
        assert!(matches!(
            apply_decision(&mut q, &mut ids, "nope", Decision::Reject, &mut src),
            Err(Error::UnknownReviewItem(_))
        ));
        assert!(matches!(
            apply_decision(&mut q, &mut ids, &amb_id, Decision::Accept { candidate: 5 }, &mut src),
            Err(Error::BadCandidate { .. })
        ));
        assert!(matches!(
            apply_decision(&mut q, &mut ids, &ren_id, Decision::Reject, &mut src),
            Err(Error::StaleItem { .. })
        ));
        assert_eq!(ids, fresh(), "failed decisions leave the map alone");
        assert_eq!(q, queue, "failed decisions leave the queue alone");

        ids.insert(key("d.ts#other"), id("n1"));
        assert!(matches!(
            apply_decision(&mut q, &mut ids, &amb_id, Decision::Accept { candidate: 0 }, &mut src),
            Err(Error::CandidateTaken { .. })
        ));

        apply_decision(&mut q, &mut ids, &amb_id, Decision::Reject, &mut src).unwrap();
        assert!(matches!(
            apply_decision(&mut q, &mut ids, &amb_id, Decision::Reject, &mut src),
            Err(Error::AlreadyDecided(_))
        ));
    }

    #[test]
    fn test_absorb_keeps_existing_decisions() {
        let item = ReviewItem::new(ReviewKind::Split, key("b.ts"), vec![candidate("a.ts", "n1")], 60);
        let mut decided = item.clone();
        decided.decision = Some(Decision::Reject);
        let mut queue = queue_of(decided.clone());
        queue.absorb(queue_of(item)).unwrap();
        assert_eq!(queue.items, vec![decided]);
    }

    #[test]
    fn test_absorb_refuses_a_colliding_id() {
        let item = ReviewItem::new(ReviewKind::Split, key("b.ts"), vec![candidate("a.ts", "n1")], 60);
        let mut other = ReviewItem::new(ReviewKind::Split, key("c.ts"), vec![candidate("a.ts", "n1")], 60);
        other.id = item.id.clone();
        let mut queue = queue_of(item);
        assert!(matches!(queue.absorb(queue_of(other)), Err(Error::ReviewIdCollision(_))));
        assert_eq!(queue.items.len(), 1);
    }

    #[test]
    fn test_queue_serde_round_trip() {
        let mut item = ReviewItem::new(ReviewKind::Merge, key("b.ts"), vec![candidate("a.ts", "n1")], 60);
        item.decision = Some(Decision::Accept { candidate: 0 });
        let queue = queue_of(item);
        let json = serde_json::to_string(&queue).unwrap();
        assert_eq!(serde_json::from_str::<ReviewQueue>(&json).unwrap(), queue);
    }
}
