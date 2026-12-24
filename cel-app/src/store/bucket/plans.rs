//! Plans and releases over the bucket.
//!
//! ```text
//! plans/<name>.json             a plan
//! plans/releases/<name>.json    a release
//! ```
//!
//! Unlike a layer record, a document is one object that is replaced: a plan changes with every chat
//! line and finished step, so a version per change would grow without end and make every listing
//! slower. Each write is conditional on the ETag last fetched, so a writer that did not see a
//! teammate's change is refused and nothing is overwritten unseen. A removal replaces the object
//! with one that says so; an object that merely vanishes is not a removal, and whoever still has the
//! document sends it again.
//!
//! The document as it last matched the bucket is kept locally. Against it, a side that differs has
//! changed: only here is *ahead*, only in the bucket *behind*. When both have, it is the base their
//! changes are combined against.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::cache::{PlanBody, PlanCopy, PlanSet};
use super::client::{BucketCreate, BucketReplace, ETag};
use super::store::BucketStore;
use super::wire::WireError;
use crate::error::Error;
use crate::plans::{DocumentKind, PlanStore};
use crate::releases::RELEASES_SUBDIR;
use crate::store::ModelStore;
use crate::store::remote::{
    DivergedReason, PLAN_RECORDS, RELEASE_RECORDS, RecordStanding, RecordsAdvance, RecordsReceipt,
};

const PLANS_PREFIX: &str = "plans/";
const JSON_SUFFIX: &str = ".json";
const SCHEMA: &str = "cel.store-plan";
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanWire {
    document: Option<Value>,
    removed: bool,
    schema: String,
    version: u32,
}

fn plan_key(kind: DocumentKind, name: &str) -> String {
    match kind {
        DocumentKind::Plan => format!("{PLANS_PREFIX}{name}{JSON_SUFFIX}"),
        DocumentKind::Release => format!("{PLANS_PREFIX}{RELEASES_SUBDIR}/{name}{JSON_SUFFIX}"),
    }
}

/// The document a key names; `None` for any other key.
fn parse_plan_key(key: &str) -> Option<(DocumentKind, String)> {
    let path = key.strip_prefix(PLANS_PREFIX)?.strip_suffix(JSON_SUFFIX)?;
    let (kind, name) = match path.split_once('/') {
        None => (DocumentKind::Plan, path),
        Some((RELEASES_SUBDIR, name)) => (DocumentKind::Release, name),
        Some(_) => return None,
    };
    cel_core::validate_plan_name(name).is_ok().then(|| (kind, name.to_owned()))
}

/// How reports name the document.
fn report_name(kind: DocumentKind, name: &str) -> String {
    match kind {
        DocumentKind::Plan => format!("{PLAN_RECORDS}{name}"),
        DocumentKind::Release => format!("{RELEASE_RECORDS}{name}"),
    }
}

fn encode(document: Option<&str>) -> Result<String, WireError> {
    let document = document.map(serde_json::from_str).transpose().map_err(|_| WireError::Malformed)?;
    let wire = PlanWire { removed: document.is_none(), document, schema: SCHEMA.to_owned(), version: VERSION };
    serde_json::to_string_pretty(&wire).map(|text| text + "\n").map_err(|_| WireError::Malformed)
}

/// Whether nothing in `document` is missing from `text`, which is how this build writes it. A field a
/// newer cel added would otherwise vanish for everyone at this client's next push.
fn keeps_everything(document: &Value, text: &str) -> bool {
    fn within(part: &Value, whole: &Value) -> bool {
        match (part, whole) {
            (Value::Object(part), Value::Object(whole)) => {
                part.iter().all(|(key, value)| whole.get(key).is_some_and(|other| within(value, other)))
            }
            (Value::Array(part), Value::Array(whole)) => {
                part.len() == whole.len() && part.iter().zip(whole).all(|(a, b)| within(a, b))
            }
            _ => part == whole,
        }
    }
    serde_json::from_str(text).is_ok_and(|whole| within(document, &whole))
}

/// What the bytes of an object say about the document `name`. They are untrusted.
fn decode(kind: DocumentKind, name: &str, bytes: &[u8]) -> PlanBody {
    let wire: PlanWire = match serde_json::from_slice(bytes) {
        Ok(wire) => wire,
        Err(e) => return PlanBody::Refused(format!("the object is not a stored plan: {e}")),
    };
    if wire.schema != SCHEMA || wire.version != VERSION {
        return PlanBody::Refused(format!(
            "schema {:?} version {} is not one this build reads",
            wire.schema, wire.version
        ));
    }
    match (wire.removed, wire.document) {
        (true, None) => PlanBody::Gone,
        (false, Some(document)) => match PlanStore::normalize(kind, name, &document.to_string()) {
            Ok(text) if keeps_everything(&document, &text) => PlanBody::Live(text),
            Ok(_) => PlanBody::Refused("it has fields this build does not know and would lose".to_owned()),
            Err(reason) => PlanBody::Refused(reason),
        },
        _ => PlanBody::Refused("the object both holds and removes the document, or neither".to_owned()),
    }
}

/// `copy` with its text as this build writes it, so that a copy another version of cel kept does not
/// read as a change.
fn as_written_now(kind: DocumentKind, name: &str, copy: PlanCopy) -> PlanCopy {
    let body = match copy.body {
        PlanBody::Live(text) => match PlanStore::normalize(kind, name, &text) {
            Ok(text) => PlanBody::Live(text),
            Err(reason) => PlanBody::Refused(reason),
        },
        other => other,
    };
    PlanCopy { body, ..copy }
}

/// An entry, or the name of a document that could not be read and why.
type Read = Result<Entry, (String, Error)>;

/// A document as the local store, the last fetch and the last match each have it.
struct Entry {
    kind: DocumentKind,
    name: String,
    local: Option<String>,
    matched: Option<PlanCopy>,
    fetched: Option<PlanCopy>,
}

enum Standing {
    Settled,
    Ahead,
    Behind,
    Diverged(DivergedReason),
    /// Both sides changed the document; the next advance tries to combine them.
    BothChanged,
}

fn text_of(copy: Option<&PlanCopy>) -> Option<&str> {
    match copy.map(|copy| &copy.body) {
        Some(PlanBody::Live(text)) => Some(text),
        _ => None,
    }
}

impl Entry {
    fn report_name(&self) -> String {
        report_name(self.kind, &self.name)
    }

    /// The document with the changes of both sides, or what keeps them apart.
    fn merged(&self) -> Result<String, String> {
        let texts = (text_of(self.matched.as_ref()), self.local.as_deref(), text_of(self.fetched.as_ref()));
        let (Some(base), Some(ours), Some(theirs)) = texts else {
            return Err("each side made its own under this name".to_owned());
        };
        PlanStore::merge(self.kind, &self.name, [base, ours, theirs])
    }

    fn standing(&self) -> Standing {
        let (local, base) = (self.local.as_deref(), text_of(self.matched.as_ref()));
        let Some(fetched) = &self.fetched else {
            // Never sent, or lost by the bucket: sent (again) while there is something to send.
            return if local.is_some() { Standing::Ahead } else { Standing::Settled };
        };
        if let PlanBody::Refused(reason) = &fetched.body {
            return Standing::Diverged(DivergedReason::Unreadable(reason.clone()));
        }
        let theirs = text_of(Some(fetched));
        if local == theirs {
            return Standing::Settled;
        }
        match (local != base, theirs != base) {
            (true, false) => Standing::Ahead,
            (false, _) => Standing::Behind,
            (true, true) if local.is_none() || theirs.is_none() => Standing::Diverged(DivergedReason::RemovedOnOneSide),
            (true, true) => Standing::BothChanged,
        }
    }
}

impl BucketStore {
    fn plans(&self) -> Result<PlanStore, Error> {
        self.plans_dir()?.map(PlanStore::in_dir).ok_or_else(|| Error::NoRemote { backend: self.backend().to_string() })
    }

    /// Every document any of the three sides knows, sorted, or why one could not be read. A side
    /// that cannot be read is not a side that is missing, so such a document is left alone.
    fn plan_entries(&self, plans: &PlanStore) -> Result<Vec<Read>, Error> {
        let mut entries = Vec::new();
        for kind in [DocumentKind::Release, DocumentKind::Plan] {
            let mut names: BTreeSet<String> = plans.document_names(kind)?;
            names.extend(self.cache.plan_copy_names(PlanSet::Fetched, kind)?);
            names.extend(self.cache.plan_copy_names(PlanSet::Matched, kind)?);
            for name in names {
                let read = || -> Result<Entry, Error> {
                    let copy = |set| -> Result<Option<PlanCopy>, Error> {
                        Ok(self.cache.plan_copy(set, kind, &name)?.map(|copy| as_written_now(kind, &name, copy)))
                    };
                    Ok(Entry {
                        kind,
                        name: name.clone(),
                        local: plans.document(kind, &name)?,
                        matched: copy(PlanSet::Matched)?,
                        fetched: copy(PlanSet::Fetched)?,
                    })
                };
                entries.push(read().map_err(|e| (report_name(kind, &name), e)));
            }
        }
        Ok(entries)
    }

    /// Brings the cache of the bucket's plans up to date, reading only the objects whose ETag
    /// changed. Returns the ones that could not be fetched, each with why; the copy held before is
    /// kept for them. Only the listing fails the whole fetch.
    pub(super) fn fetch_plans(&self) -> Result<Vec<(String, String)>, Error> {
        let mut listed = BTreeSet::new();
        let mut unfetched = Vec::new();
        for entry in self.bucket()?.list(PLANS_PREFIX)? {
            let Some((kind, name)) = parse_plan_key(&entry.key) else {
                continue;
            };
            if let Err(e) = self.fetch_plan(kind, &name, &entry.key, &entry.etag) {
                unfetched.push((report_name(kind, &name), e.to_string()));
            }
            listed.insert((kind, name));
        }
        for kind in [DocumentKind::Plan, DocumentKind::Release] {
            for name in self.cache.plan_copy_names(PlanSet::Fetched, kind)? {
                if !listed.contains(&(kind, name.clone())) {
                    self.cache.drop_plan_copy(PlanSet::Fetched, kind, &name)?;
                }
            }
        }
        Ok(unfetched)
    }

    fn fetch_plan(&self, kind: DocumentKind, name: &str, key: &str, listed: &ETag) -> Result<(), Error> {
        // A damaged copy is fetched again, and so is one an older build may have refused.
        if let Ok(Some(held)) = self.cache.plan_copy(PlanSet::Fetched, kind, name)
            && held.etag == *listed
            && !matches!(held.body, PlanBody::Refused(_))
        {
            return Ok(());
        }
        match self.bucket()?.get(key)? {
            Some(got) => {
                let copy = PlanCopy { etag: got.etag, body: decode(kind, name, &got.bytes) };
                self.cache.put_plan_copy(PlanSet::Fetched, kind, name, &copy)
            }
            // Gone since the listing.
            None => self.cache.drop_plan_copy(PlanSet::Fetched, kind, name),
        }
    }

    pub(super) fn plans_standing(&self, standing: &mut RecordStanding) -> Result<(), Error> {
        for entry in self.plan_entries(&self.plans()?)? {
            match entry {
                Err((name, _)) => standing.diverged.push(name),
                Ok(entry) => match entry.standing() {
                    Standing::Settled => {}
                    Standing::Ahead => standing.ahead.push(entry.report_name()),
                    Standing::Behind => standing.behind.push(entry.report_name()),
                    Standing::Diverged(_) | Standing::BothChanged => standing.diverged.push(entry.report_name()),
                },
            }
        }
        Ok(())
    }

    /// Sends every document that is ahead. Never fails: one that cannot be sent is a warning, and the
    /// others still go.
    pub(super) fn send_plans(&self, receipt: &mut RecordsReceipt) {
        let entries = match self.plans().and_then(|plans| self.plan_entries(&plans)) {
            Ok(entries) => entries,
            Err(e) => {
                receipt.warnings.push(format!("plans could not be read, so none was sent: {e}"));
                return;
            }
        };
        for entry in entries {
            match entry {
                Err((name, e)) => receipt.warnings.push(format!("{name} was not sent: {e}")),
                Ok(entry) if matches!(entry.standing(), Standing::Ahead) => match self.send_plan(&entry) {
                    Ok(true) => receipt.pushed.push(entry.report_name()),
                    Ok(false) => receipt.warnings.push(format!(
                        "another writer sent {} first; the next fetch brings it in",
                        entry.report_name()
                    )),
                    Err(e) => receipt.warnings.push(format!("{} was not sent: {e}", entry.report_name())),
                },
                Ok(_) => {}
            }
        }
    }

    /// Writes the document over the version last fetched; `false` when the bucket has moved on.
    fn send_plan(&self, entry: &Entry) -> Result<bool, Error> {
        let key = plan_key(entry.kind, &entry.name);
        let text = self.encoded(&key, encode(entry.local.as_deref()))?;
        let bucket = self.bucket()?;
        let written = match &entry.fetched {
            None => match bucket.create(&key, text.as_bytes())? {
                BucketCreate::Created(etag) => Some(etag),
                BucketCreate::AlreadyExists => None,
            },
            Some(seen) => match bucket.replace(&key, text.as_bytes(), &seen.etag)? {
                BucketReplace::Replaced(etag) => Some(etag),
                BucketReplace::Stale => None,
            },
        };
        // An object holding exactly our text is our own write whose answer was lost.
        let written = match written {
            Some(etag) => Some(etag),
            None => bucket.landed(&key, text.as_bytes())?,
        };
        let Some(etag) = written else {
            return Ok(false);
        };
        let body = entry.local.clone().map_or(PlanBody::Gone, PlanBody::Live);
        let copy = PlanCopy { etag, body };
        self.cache.put_plan_copy(PlanSet::Fetched, entry.kind, &entry.name, &copy)?;
        self.cache.put_plan_copy(PlanSet::Matched, entry.kind, &entry.name, &copy)?;
        Ok(true)
    }

    /// Makes each document the bucket alone changed the local one, and combines the ones both sides
    /// changed; one that cannot be combined is left as each has it. Releases go first, so a plan that arrives finds the release it ships with.
    pub(super) fn advance_plans(&self, done: &mut RecordsAdvance) -> Result<(), Error> {
        let plans = self.plans()?;
        for entry in self.plan_entries(&plans)? {
            let entry = match entry {
                Ok(entry) => entry,
                Err((name, e)) => {
                    done.diverged.push((name, DivergedReason::Unreadable(e.to_string())));
                    continue;
                }
            };
            match entry.standing() {
                Standing::Ahead => {}
                Standing::Diverged(reason) => done.diverged.push((entry.report_name(), reason)),
                Standing::Settled => {
                    if let Err(e) = self.settle_plan(&entry) {
                        done.diverged.push((entry.report_name(), DivergedReason::Failed(e.to_string())));
                    }
                }
                Standing::Behind => match self.settle_on(&plans, &entry, text_of(entry.fetched.as_ref())) {
                    Ok(true) => done.advanced.push(entry.report_name()),
                    // A local write landed meanwhile; the next advance starts from what is there.
                    Ok(false) => {}
                    Err(e) => done.diverged.push((entry.report_name(), DivergedReason::Failed(e.to_string()))),
                },
                Standing::BothChanged => match entry.merged() {
                    Err(clash) => done.diverged.push((entry.report_name(), DivergedReason::PlanClash(clash))),
                    Ok(merged) => match self.settle_on(&plans, &entry, Some(&merged)) {
                        Ok(true) => done.merged.push(entry.report_name()),
                        Ok(false) => {}
                        Err(e) => done.diverged.push((entry.report_name(), DivergedReason::Failed(e.to_string()))),
                    },
                },
            }
        }
        Ok(())
    }

    /// Makes `next` the local document, with the bucket's version as the one it moved on from;
    /// `false` when the local one changed meanwhile.
    fn settle_on(&self, plans: &PlanStore, entry: &Entry, next: Option<&str>) -> Result<bool, Error> {
        if !plans.swap_document(entry.kind, &entry.name, entry.local.as_deref(), next)? {
            return Ok(false);
        }
        self.settle_plan(entry)?;
        Ok(true)
    }

    /// Records that the local document is what the bucket was last seen to hold.
    fn settle_plan(&self, entry: &Entry) -> Result<(), Error> {
        match &entry.fetched {
            Some(fetched) if entry.matched.as_ref() != Some(fetched) => {
                self.cache.put_plan_copy(PlanSet::Matched, entry.kind, &entry.name, fetched)
            }
            Some(_) => Ok(()),
            None => self.cache.drop_plan_copy(PlanSet::Matched, entry.kind, &entry.name),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_plan_key_round_trips_and_refuses_other_keys() {
        for (kind, name) in
            [(DocumentKind::Plan, "a.b_c-1"), (DocumentKind::Release, "r"), (DocumentKind::Plan, "releases")]
        {
            assert_eq!(parse_plan_key(&plan_key(kind, name)), Some((kind, name.to_owned())));
        }
        for key in [
            "plans/",
            "plans/.json",
            "plans/x",
            "plans/other/x.json",
            "plans/releases/a/b.json",
            "plans/..json",
            "records/x.json",
        ] {
            assert_eq!(parse_plan_key(key), None, "{key}");
        }
    }

    #[test]
    fn test_plan_object_that_is_not_a_plan_is_refused() {
        let plan = serde_json::to_string(&cel_core::Plan::new("p", "P").expect("plan")).expect("json");
        assert!(matches!(
            decode(DocumentKind::Plan, "p", encode(Some(&plan)).expect("encode").as_bytes()),
            PlanBody::Live(_)
        ));
        assert_eq!(decode(DocumentKind::Plan, "p", encode(None).expect("encode").as_bytes()), PlanBody::Gone);
        let wire = |document: &str, removed: bool, version: u32| {
            format!(
                r#"{{"document": {document}, "removed": {removed}, "schema": "cel.store-plan", "version": {version}}}"#
            )
        };
        for (what, name, kind, text) in [
            ("not json", "p", DocumentKind::Plan, "x".to_owned()),
            ("a newer version", "p", DocumentKind::Plan, wire(&plan, false, 2)),
            ("removed yet present", "p", DocumentKind::Plan, wire(&plan, true, 1)),
            ("neither", "p", DocumentKind::Plan, wire("null", false, 1)),
            ("another plan's object", "q", DocumentKind::Plan, wire(&plan, false, 1)),
            ("a plan under releases", "p", DocumentKind::Release, wire(&plan, false, 1)),
            (
                "a plan that breaks the rules",
                "p",
                DocumentKind::Plan,
                wire(r#"{"name":"p","title":"P","nodes":[],"edges":[]}"#, false, 1),
            ),
        ] {
            assert!(matches!(decode(kind, name, text.as_bytes()), PlanBody::Refused(_)), "{what}");
        }
    }
}
