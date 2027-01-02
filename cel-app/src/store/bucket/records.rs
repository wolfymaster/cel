//! Layer and draft records over the bucket.
//!
//! ```text
//! records/<kind>/<layer>/v<n>/record.json    one immutable version of a record
//! objects/<sha256>                           the spec of a version that has one
//! ```
//!
//! `<kind>` is `layers` for a branch layer's record and `drafts` for a draft's, `<layer>` the
//! layer name with `/` as `%2F`, and `<n>` the version as exactly 20 digits (`v00000000000000000003`),
//! so that the lexical order of the keys is the numeric order of the versions; a key with any
//! other width is not a record. A writer based on the highest version `n` creates `v<n+1>` with
//! `If-None-Match`; one that finds it taken lost the race and sends nothing, and its record is
//! merged with the winner's after the next fetch. A removal is a version too (a tombstone), so a
//! record that was removed is never mistaken for one that was never there.
//!
//! Every fetch lists all of `records/` recursively, so its cost grows with the number of versions
//! ever written until an operator prunes old versions. Only the newest version of each record is
//! ever read.
//!
//! A record that vanishes from the bucket's listing (an operator's prune, a lifecycle expiry) is
//! not removed anywhere: removal travels only as a tombstone, so whoever still holds the record
//! sends it again.
//!
//! Only a draft's removal is sent. A branch layer's record is retired locally by the watcher when
//! its branch goes away, which is one developer's housekeeping and not a decision about the
//! teammates' copies: the bucket keeps its record as the seed of any branch layer started from it.
//!
//! The version numbers of the bucket and of the local `FileLayerStore` are independent counters.
//! What ties a local record to the bucket is its `Mark`: the bucket version it last matched, the
//! local version it had then, and the text of that bucket version, which is the common ancestor of
//! a merge. The local record is *ahead* when its version is not the marked one and the bucket's
//! highest still is, *behind* in the opposite case and *diverged* when both moved.
//!
//! The local layer store holds every record a reader of the store sees. A draft that exists only
//! in the bucket is written into it when the records are advanced, so a read never touches the
//! bucket. A branch layer's record that exists only in the bucket stays in the fetched cache and
//! seeds the branch layer through `LayerStore::seed_from_remote`: it is not a layer of this store,
//! and its removal here is never sent.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::cache::{Cache, FetchedBody, Mark};
use super::client::BucketCreate;
use super::store::{BucketStore, object_key};
use super::wire::{Digest, RecordBody, RecordKind};
use crate::config::NarrationLimits;
use crate::error::Error;
use crate::narration::MergeNote;
use crate::store::ModelStore;
use crate::store::file_layers::{decode_name, encode_name};
use crate::store::layer_merge::{RecordMerge, merge_records};
use crate::store::layers::{LayerRecord, LayerStore, record_from_files, record_to_json};
use crate::store::remote::{DivergedReason, RecordNote, RecordStanding, RecordsAdvance, RecordsReceipt};

pub(super) const RECORDS_DIR: &str = "records/";
const RECORD_FILE: &str = "record.json";
const VERSION_PREFIX: &str = "v";
/// `u64::MAX` has 20 digits.
const VERSION_DIGITS: usize = 20;

pub(super) fn record_key(kind: RecordKind, layer: &str, version: u64) -> String {
    let version = format!("{VERSION_PREFIX}{version:0VERSION_DIGITS$}");
    format!("{RECORDS_DIR}{}/{}/{version}/{RECORD_FILE}", kind.dir(), encode_name(layer))
}

/// The record a key like `records/drafts/plan/v00000000000000000003/record.json` names; `None` for any other key.
pub(super) fn parse_record_key(key: &str) -> Option<(RecordKind, String, u64)> {
    let mut parts = key.strip_prefix(RECORDS_DIR)?.split('/');
    let kind = RecordKind::from_dir(parts.next()?)?;
    let layer = decode_name(parts.next()?).ok()?;
    let version_part = parts.next()?;
    let version = version_part.strip_prefix(VERSION_PREFIX)?.parse::<u64>().ok().filter(|version| *version > 0)?;
    let canonical = version_part == format!("{VERSION_PREFIX}{version:0VERSION_DIGITS$}");
    (canonical && parts.next()? == RECORD_FILE && parts.next().is_none()).then_some((kind, layer, version))
}

/// The newest version of a record the last fetch saw.
pub(super) enum Remote {
    Live(LiveRemote),
    /// The version removes the record.
    Gone {
        version: u64,
    },
    /// The version is not a record this client reads; `reason` says why.
    Unreadable {
        version: u64,
        reason: String,
    },
}

/// A version that is a record.
pub(super) struct LiveRemote {
    version: u64,
    record: Box<LayerRecord>,
    /// The version as the bucket holds it, which a mark keeps as the common ancestor of a merge.
    text: String,
}

impl Remote {
    fn version(&self) -> u64 {
        match self {
            Self::Live(live) => live.version,
            Self::Gone { version } | Self::Unreadable { version, .. } => *version,
        }
    }
}

/// What the version text `text` holds as the record `layer` of `kind`: the record, `None` for a
/// removal, or why it is not a record. The text is untrusted.
fn decode(cache: &Cache, kind: RecordKind, layer: &str, text: &str) -> Result<Option<LayerRecord>, String> {
    let body = RecordBody::parse(text.as_bytes()).map_err(|e| format!("the version {}", e.reason()))?;
    let RecordBody::Live { json, spec } = body else {
        return Ok(None);
    };
    let spec = spec
        .map(|digest| match cache.object(&digest) {
            Ok(Some(spec)) => Ok(spec.into_bytes()),
            Ok(None) => Err("its spec object was not fetched".to_owned()),
            Err(e) => Err(e.to_string()),
        })
        .transpose()?;
    let record = record_from_files(layer, json.as_bytes(), spec).map_err(|e| e.to_string())?;
    if record.origin != kind.origin() {
        return Err(format!("its origin does not belong under {}", kind.dir()));
    }
    Ok(Some(record))
}

/// The newest fetched version of a record, read; `None` when none was fetched.
pub(super) fn read_fetched(cache: &Cache, kind: RecordKind, layer: &str) -> Result<Option<Remote>, Error> {
    let Some(fetched) = cache.fetched_record(kind, layer)? else {
        return Ok(None);
    };
    let version = fetched.version;
    let text = match fetched.body {
        FetchedBody::Text(text) => text,
        FetchedBody::Refused(reason) => return Ok(Some(Remote::Unreadable { version, reason })),
    };
    Ok(Some(match decode(cache, kind, layer, &text) {
        Ok(Some(record)) => Remote::Live(LiveRemote { version, record: Box::new(record), text }),
        Ok(None) => Remote::Gone { version },
        Err(reason) => Remote::Unreadable { version, reason },
    }))
}

/// A record as the local store, the last fetch and the mark each have it.
struct Entry {
    kind: RecordKind,
    layer: String,
    local: Option<LayerRecord>,
    mark: Option<Mark>,
    remote: Option<Remote>,
    /// Why one of the three could not be read. Such a record is neither sent, nor settled, nor
    /// advanced: a side that cannot be read is not a side that is missing.
    unreadable: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Standing {
    /// Nothing to send and nothing to bring in here; a remote-only record is `Settled` too.
    Settled,
    Ahead,
    Behind,
    Diverged,
    /// Something about the record could not be read; carries what.
    Unreadable(String),
}

impl Entry {
    fn name(&self) -> String {
        self.kind.record_name(&self.layer)
    }

    fn remote_version(&self) -> u64 {
        self.remote.as_ref().map_or(0, Remote::version)
    }

    /// A draft removed here whose removal the bucket has not seen. A branch layer's record that
    /// goes away locally is the watcher retiring it, which the bucket is not told.
    fn removed_here(&self) -> bool {
        self.local.is_none()
            && self.kind == RecordKind::Draft
            && self.mark.as_ref().is_some_and(|mark| mark.base.is_some())
    }

    /// Where the record stands. The bucket counts as moved when its version is any other than the
    /// marked one, lower included: a record the bucket lost and got again restarts below it.
    fn standing(&self) -> Standing {
        if let Some(reason) = &self.unreadable {
            return Standing::Unreadable(reason.clone());
        }
        if self.removed_here() {
            let seen = self.mark.as_ref().map_or(0, |mark| mark.matched_remote);
            return match &self.remote {
                None | Some(Remote::Gone { .. }) => Standing::Settled,
                Some(remote) if remote.version() == seen => Standing::Ahead,
                Some(_) => Standing::Diverged,
            };
        }
        let Some(local) = &self.local else {
            // A version nobody here can read is news that a person has to look at.
            return match self.remote {
                Some(Remote::Unreadable { .. }) => Standing::Diverged,
                _ => Standing::Settled,
            };
        };
        let Some(mark) = &self.mark else {
            return match &self.remote {
                None | Some(Remote::Gone { .. }) => Standing::Ahead,
                Some(_) => Standing::Diverged,
            };
        };
        let changed = local.version != mark.matched_local;
        if self.remote.is_none() {
            return if changed { Standing::Ahead } else { Standing::Settled };
        }
        match (changed, self.remote_version() != mark.matched_remote) {
            (false, false) => Standing::Settled,
            (true, false) => Standing::Ahead,
            (false, true) => Standing::Behind,
            (true, true) => Standing::Diverged,
        }
    }
}

/// What became of a record both sides changed.
enum Combined {
    Merged(Vec<RecordNote>),
    Advanced(Vec<RecordNote>),
    /// A local write landed meanwhile; the next advance starts again from what is there.
    Skipped,
    Left(DivergedReason),
}

/// Whether two records are the same but for the local counter.
fn same_content(a: &LayerRecord, b: &LayerRecord) -> bool {
    LayerRecord { version: 0, ..a.clone() } == LayerRecord { version: 0, ..b.clone() }
}

/// Writes `record` as the new version of the layer whose current local version is `based_on` (0:
/// none). `None` when a local write got in first.
fn put_local(layers: &dyn LayerStore, based_on: u64, record: &LayerRecord) -> Result<Option<LayerRecord>, Error> {
    match layers.put(LayerRecord { version: based_on, ..record.clone() }) {
        Ok(stored) => Ok(Some(stored)),
        Err(Error::StaleVersion { .. } | Error::UnknownLayer(_) | Error::RefMovedUnderVersion { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

/// What a fetch of the records found.
pub(super) struct RecordsFetch {
    /// Records held only as fetched copies whose copy changed, as reports name them.
    pub(super) moved: Vec<String>,
    /// Records whose newest version could not be fetched, each with why; the copy held before is
    /// still the one served.
    pub(super) unfetched: Vec<(String, String)>,
}

/// Removes the local record if it still is the one `seen`. `false` when it moved.
fn remove_local(layers: &dyn LayerStore, seen: &LayerRecord) -> Result<bool, Error> {
    match layers.remove_seen(seen) {
        Ok(_) => Ok(true),
        Err(Error::UnknownLayer(_) | Error::StaleVersion { .. } | Error::LayerExists(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

impl BucketStore {
    /// Every record any of the local store, the fetched cache and the marks knows, sorted. A
    /// record one of them cannot read is an entry that says why.
    fn record_entries(&self, layers: &dyn LayerStore) -> Result<Vec<Entry>, Error> {
        let listing = layers.list()?;
        let mut locals: BTreeMap<(RecordKind, String), LayerRecord> = BTreeMap::new();
        for record in listing.records {
            locals.insert((RecordKind::of(record.origin), record.name.clone()), record);
        }
        // The local store names a record it could not read by its directory, which is the layer's
        // encoded name; its origin is unknown, so the damage counts under both kinds.
        let damaged: BTreeMap<String, String> = listing
            .unreadable
            .iter()
            .filter_map(|(encoded, why)| Some((decode_name(encoded).ok()?, why.to_string())))
            .collect();
        let mut keys: BTreeSet<(RecordKind, String)> = locals.keys().cloned().collect();
        keys.extend(self.cache.marks()?);
        keys.extend(self.cache.fetched_records()?.into_iter().map(|(kind, layer, _)| (kind, layer)));
        let mut entries = Vec::with_capacity(keys.len());
        for (kind, layer) in keys {
            let mut unreadable = damaged.get(&layer).map(|why| format!("the local record could not be read: {why}"));
            let mark = self.cache.mark(kind, &layer).unwrap_or_else(|e| {
                unreadable.get_or_insert(format!("its mark could not be read: {e}"));
                None
            });
            let remote = read_fetched(&self.cache, kind, &layer).unwrap_or_else(|e| {
                unreadable.get_or_insert(format!("its fetched copy could not be read: {e}"));
                None
            });
            entries.push(Entry { local: locals.remove(&(kind, layer.clone())), mark, remote, unreadable, kind, layer });
        }
        Ok(entries)
    }

    /// Brings the cache of the bucket's records up to date: the newest version of each record
    /// whose newest version changed, and forgets the records the bucket no longer has; a local
    /// record the bucket lost is kept and sent again. A version that
    /// is not a record, or is too large, is kept as a refusal that reads as unreadable, so one bad
    /// record never stops the others. A record whose version cannot be fetched keeps the copy held
    /// and is reported in `RecordsFetch::unfetched`; only the listing fails the whole fetch.
    pub(super) fn fetch_records(&self) -> Result<RecordsFetch, Error> {
        let mut newest: BTreeMap<(RecordKind, String), u64> = BTreeMap::new();
        for entry in self.bucket()?.list(RECORDS_DIR)? {
            if let Some((kind, layer, version)) = parse_record_key(&entry.key) {
                let highest = newest.entry((kind, layer)).or_insert(version);
                *highest = (*highest).max(version);
            }
        }
        let held: BTreeMap<(RecordKind, String), u64> =
            self.cache.fetched_records()?.into_iter().map(|(kind, layer, version)| ((kind, layer), version)).collect();
        let mut changed = Vec::new();
        let mut unfetched = Vec::new();
        for ((kind, layer), version) in &newest {
            if held.get(&(*kind, layer.clone())) == Some(version) {
                continue;
            }
            match self.fetch_version(*kind, layer, *version) {
                Ok(Some(body)) => {
                    self.cache.put_fetched_record(*kind, layer, *version, &body)?;
                    changed.push((*kind, layer.clone()));
                }
                Ok(None) => {}
                Err(e) => unfetched.push((kind.record_name(layer), e.to_string())),
            }
        }
        let layers = self.local.layer_store()?;
        for (kind, layer) in held.keys().filter(|key| !newest.contains_key(*key)) {
            self.cache.drop_fetched_record(*kind, layer)?;
            self.resend_what_the_bucket_lost(layers.as_ref(), *kind, layer)?;
        }
        let local: BTreeSet<(RecordKind, String)> =
            layers.list()?.records.into_iter().map(|record| (RecordKind::of(record.origin), record.name)).collect();
        let mut moved: Vec<String> = changed
            .into_iter()
            .filter(|key| !local.contains(key))
            .map(|(kind, layer)| kind.record_name(&layer))
            .collect();
        moved.sort();
        unfetched.sort();
        Ok(RecordsFetch { moved, unfetched })
    }

    /// What the bucket holds as version `version` of a record, with the spec it names fetched
    /// first, so a copy that is kept never lacks its spec. `None` when the version is gone since
    /// the listing. A spec the bucket refuses leaves the version unreadable, not the fetch failed.
    fn fetch_version(&self, kind: RecordKind, layer: &str, version: u64) -> Result<Option<FetchedBody>, Error> {
        let got = match self.bucket()?.get(&record_key(kind, layer, version)) {
            Ok(Some(got)) => got,
            Ok(None) => return Ok(None),
            Err(e @ Error::ObjectTooLarge { .. }) => return Ok(Some(FetchedBody::Refused(e.to_string()))),
            Err(e) => return Err(e),
        };
        let Ok(text) = String::from_utf8(got.bytes) else {
            return Ok(Some(FetchedBody::Refused("the version is not valid UTF-8".to_owned())));
        };
        self.fetch_spec_of(&text)?;
        Ok(Some(FetchedBody::Text(text)))
    }

    /// A record the bucket no longer lists is not a decision to remove it: an operator's prune or a
    /// lifecycle expiry would otherwise delete every teammate's copy. Only a tombstone removes a
    /// record. The local record stays and is made to stand ahead (its mark's local version is
    /// reset), so the next push sends it again above the highest bucket version this side has seen.
    /// A mark or local record that cannot be read leaves the record alone: its standing reports it.
    fn resend_what_the_bucket_lost(&self, layers: &dyn LayerStore, kind: RecordKind, layer: &str) -> Result<(), Error> {
        let Ok(Some(mark)) = self.cache.mark(kind, layer) else {
            return Ok(());
        };
        let Ok(Some(local)) = layers.get(layer) else {
            return Ok(());
        };
        if RecordKind::of(local.origin) == kind && mark.base.is_some() {
            self.cache.put_mark(kind, layer, &Mark { matched_local: 0, ..mark })?;
        }
        Ok(())
    }

    /// Makes sure the cache has the spec object a record version names, if it names one. One the
    /// bucket lacks, refuses or serves corrupt fails the record's fetch, so the version is not
    /// cached and the next fetch tries it again once the object is restored.
    fn fetch_spec_of(&self, text: &str) -> Result<(), Error> {
        let Ok(RecordBody::Live { spec: Some(digest), .. }) = RecordBody::parse(text.as_bytes()) else {
            return Ok(());
        };
        self.ensure_object(&digest)
    }

    pub(super) fn records_standing(&self) -> Result<RecordStanding, Error> {
        let layers = self.local.layer_store()?;
        let mut standing = RecordStanding::default();
        for entry in self.record_entries(layers.as_ref())? {
            match entry.standing() {
                Standing::Ahead => standing.ahead.push(entry.name()),
                Standing::Behind => standing.behind.push(entry.name()),
                Standing::Diverged | Standing::Unreadable(_) => standing.diverged.push(entry.name()),
                Standing::Settled => {}
            }
        }
        for names in [&mut standing.ahead, &mut standing.behind, &mut standing.diverged] {
            names.sort();
        }
        Ok(standing)
    }

    /// Sends every record that is ahead. Never fails: a record that cannot be sent is a warning,
    /// and the others still go.
    pub(super) fn send_records(&self) -> RecordsReceipt {
        let mut receipt = RecordsReceipt::default();
        let entries = self.local.layer_store().and_then(|layers| self.record_entries(layers.as_ref()));
        let entries = match entries {
            Ok(entries) => entries,
            Err(e) => {
                receipt.warnings.push(format!("layer records could not be read, so none was sent: {e}"));
                return receipt;
            }
        };
        for entry in &entries {
            match entry.standing() {
                Standing::Ahead => match self.send_record(entry) {
                    Ok(true) => receipt.pushed.push(entry.name()),
                    Ok(false) => receipt
                        .warnings
                        .push(format!("another writer sent {} first; the next fetch brings it in", entry.name())),
                    Err(e) => receipt.warnings.push(format!("{} was not sent: {e}", entry.name())),
                },
                Standing::Unreadable(reason) => {
                    receipt.warnings.push(format!("{} was not sent: {reason}", entry.name()));
                }
                Standing::Settled | Standing::Behind | Standing::Diverged => {}
            }
        }
        receipt.pushed.sort();
        receipt
    }

    /// Creates the next version of `entry` in the bucket: one above the highest version the bucket
    /// or the mark has seen, so versions never go backwards even when the bucket lost the record.
    /// `false` when another writer created it.
    fn send_record(&self, entry: &Entry) -> Result<bool, Error> {
        let seen = entry.remote_version().max(entry.mark.as_ref().map_or(0, |mark| mark.matched_remote));
        let next = seen.checked_add(1).ok_or_else(|| {
            self.corrupt(&record_key(entry.kind, &entry.layer, seen), "has a version that cannot be followed")
        })?;
        let key = record_key(entry.kind, &entry.layer, next);
        let (text, matched_local) = match &entry.local {
            Some(local) => {
                let spec = local.spec.as_ref().map(|text| (Digest::of(text.as_bytes()), text));
                // The local counter means nothing to another store, so the body leaves it out.
                let json = record_to_json(&LayerRecord { version: 0, ..local.clone() })?;
                let text =
                    self.encoded(&key, RecordBody::encode_live(&json, spec.as_ref().map(|(digest, _)| digest)))?;
                if let Some((digest, spec_text)) = &spec {
                    // An object that exists already is the same text: its name is its hash.
                    self.bucket()?.create(&object_key(digest), spec_text.as_bytes())?;
                    self.cache.put_object(digest, spec_text.as_bytes())?;
                }
                (text, local.version)
            }
            None => (self.encoded(&key, RecordBody::encode_removed())?, 0),
        };
        // A version holding exactly our text is our own write that landed before a crash or a lost
        // answer cut the push short.
        if self.bucket()?.create(&key, text.as_bytes())? == BucketCreate::AlreadyExists
            && self.bucket()?.landed(&key, text.as_bytes())?.is_none()
        {
            return Ok(false);
        }
        self.cache.put_fetched_record(entry.kind, &entry.layer, next, &FetchedBody::Text(text.clone()))?;
        let base = entry.local.is_some().then_some(text);
        self.cache.put_mark(entry.kind, &entry.layer, &Mark { base, matched_local, matched_remote: next })?;
        Ok(true)
    }

    pub(super) fn advance_all_records(&self, limits: &NarrationLimits) -> Result<RecordsAdvance, Error> {
        let layers = self.local.layer_store()?;
        let mut done = RecordsAdvance::default();
        for entry in self.record_entries(layers.as_ref())? {
            // One record that cannot be answered for is reported, never the whole advance.
            if let Err(failed) = self.advance_record(layers.as_ref(), &entry, limits, &mut done) {
                done.diverged.push((entry.name(), DivergedReason::Failed(failed.to_string())));
            }
        }
        done.advanced.sort();
        done.merged.sort();
        Ok(done)
    }

    fn advance_record(
        &self,
        layers: &dyn LayerStore,
        entry: &Entry,
        limits: &NarrationLimits,
        done: &mut RecordsAdvance,
    ) -> Result<(), Error> {
        match entry.standing() {
            Standing::Ahead => Ok(()),
            Standing::Settled => self.settle_record(layers, entry, done),
            Standing::Behind => self.fast_forward_record(layers, entry, done),
            Standing::Diverged => self.reconcile_record(layers, entry, limits, done),
            Standing::Unreadable(reason) => {
                done.diverged.push((entry.name(), DivergedReason::Unreadable(reason)));
                Ok(())
            }
        }
    }

    /// Records with nothing to merge: a draft only the bucket has is written locally, and what a
    /// removal left behind is tidied.
    fn settle_record(&self, layers: &dyn LayerStore, entry: &Entry, done: &mut RecordsAdvance) -> Result<(), Error> {
        let (kind, layer) = (entry.kind, entry.layer.as_str());
        if entry.local.is_some() {
            return Ok(());
        }
        match (&entry.remote, entry.removed_here()) {
            (Some(Remote::Live(live)), false) if kind == RecordKind::Draft => {
                let stored = match put_local(layers, 0, &live.record) {
                    Ok(Some(stored)) => stored,
                    Ok(None) => return Ok(()),
                    Err(Error::LayerExists(_)) => {
                        // A draft of the same name written meanwhile is merged by the next advance;
                        // a branch layer holding the name never is.
                        let held = layers.get(layer)?;
                        if held.is_some_and(|held| held.origin != kind.origin()) {
                            done.diverged.push((entry.name(), DivergedReason::NameTaken));
                        }
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                };
                let mark =
                    Mark { base: Some(live.text.clone()), matched_local: stored.version, matched_remote: live.version };
                self.cache.put_mark(kind, layer, &mark)?;
                done.advanced.push(entry.name());
            }
            (Some(Remote::Gone { version }), true) => {
                let mark = Mark { base: None, matched_local: 0, matched_remote: *version };
                self.cache.put_mark(kind, layer, &mark)?;
            }
            (None, true) => self.cache.drop_mark(kind, layer)?,
            (_, false) if entry.mark.as_ref().is_some_and(|mark| mark.base.is_some()) => {
                // A branch layer's record the watcher retired: the bucket keeps its copy as a seed.
                self.cache.drop_mark(kind, layer)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// The bucket moved and the local record did not: the local record becomes the bucket's, or
    /// goes when the bucket removed it.
    fn fast_forward_record(
        &self,
        layers: &dyn LayerStore,
        entry: &Entry,
        done: &mut RecordsAdvance,
    ) -> Result<(), Error> {
        let (kind, layer) = (entry.kind, entry.layer.as_str());
        let (Some(local), Some(remote)) = (&entry.local, &entry.remote) else {
            return Ok(());
        };
        match remote {
            Remote::Live(live) => {
                let Some(stored) = put_local(layers, local.version, &live.record)? else {
                    return Ok(());
                };
                let mark =
                    Mark { base: Some(live.text.clone()), matched_local: stored.version, matched_remote: live.version };
                self.cache.put_mark(kind, layer, &mark)?;
                done.advanced.push(entry.name());
            }
            Remote::Unreadable { reason, .. } => {
                done.diverged.push((entry.name(), DivergedReason::Unreadable(reason.clone())));
            }
            Remote::Gone { version } => {
                if remove_local(layers, local)? {
                    let mark = Mark { base: None, matched_local: 0, matched_remote: *version };
                    self.cache.put_mark(kind, layer, &mark)?;
                    done.advanced.push(entry.name());
                }
            }
        }
        Ok(())
    }

    /// Both sides changed the record: combine them where the records allow.
    fn reconcile_record(
        &self,
        layers: &dyn LayerStore,
        entry: &Entry,
        limits: &NarrationLimits,
        done: &mut RecordsAdvance,
    ) -> Result<(), Error> {
        let combined = match (&entry.local, &entry.remote) {
            (_, Some(Remote::Unreadable { reason, .. })) => Combined::Left(DivergedReason::Unreadable(reason.clone())),
            (None, _) | (_, Some(Remote::Gone { .. }) | None) => Combined::Left(DivergedReason::RemovedOnOneSide),
            (Some(local), Some(Remote::Live(theirs))) => self.merge_diverged(layers, entry, local, theirs, limits)?,
        };
        match combined {
            Combined::Merged(notes) => {
                done.notes.extend(notes);
                done.merged.push(entry.name());
            }
            Combined::Advanced(notes) => {
                done.notes.extend(notes);
                done.advanced.push(entry.name());
            }
            Combined::Skipped => {}
            Combined::Left(reason) => done.diverged.push((entry.name(), reason)),
        }
        Ok(())
    }

    fn merge_diverged(
        &self,
        layers: &dyn LayerStore,
        entry: &Entry,
        ours: &LayerRecord,
        theirs: &LiveRemote,
        limits: &NarrationLimits,
    ) -> Result<Combined, Error> {
        let (kind, layer) = (entry.kind, entry.layer.as_str());
        // Whatever the outcome, the bucket's version is the new common ancestor; the local record
        // stays ahead of it unless it already is the same.
        let matched =
            |matched_local| Mark { base: Some(theirs.text.clone()), matched_local, matched_remote: theirs.version };
        // Both sides hold the record already, as after a crash between writing it and marking it.
        if same_content(ours, &theirs.record) {
            self.cache.put_mark(kind, layer, &matched(ours.version))?;
            return Ok(Combined::Skipped);
        }
        // With no common version every difference counts as a change on both sides, which only
        // makes the merge more cautious. One that cannot be read is not the same: it would make an
        // unchanged side look changed, so the record is left as it is.
        let base = match entry.mark.as_ref().and_then(|mark| mark.base.as_deref()) {
            Some(text) => match decode(&self.cache, kind, layer, text) {
                Ok(base) => base,
                Err(reason) => return Ok(Combined::Left(DivergedReason::Unreadable(reason))),
            },
            None => None,
        };
        let notes_of = |notes: Vec<MergeNote>| -> Vec<RecordNote> {
            notes.into_iter().map(|note| RecordNote { record: entry.name(), note }).collect()
        };
        let unmatched = entry.mark.as_ref().map_or(0, |mark| mark.matched_local);
        // The merge picks a side by comparing versions, but the two counters are unrelated (the
        // bucket's is a sender's), so it sees both as version 0 and the result is judged by content.
        let unversioned = |record: &LayerRecord| LayerRecord { version: 0, ..record.clone() };
        let merged = match merge_records(base.as_ref(), &unversioned(ours), &unversioned(&theirs.record), limits) {
            RecordMerge::Merged { record, notes } if same_content(&record, &theirs.record) => {
                RecordMerge::TakeTheirs { notes }
            }
            RecordMerge::Merged { record, notes } if same_content(&record, ours) => RecordMerge::KeepOurs { notes },
            other => other,
        };
        match merged {
            RecordMerge::TakeTheirs { notes } => {
                let Some(stored) = put_local(layers, ours.version, &theirs.record)? else {
                    return Ok(Combined::Skipped);
                };
                self.cache.put_mark(kind, layer, &matched(stored.version))?;
                Ok(Combined::Advanced(notes_of(notes)))
            }
            RecordMerge::KeepOurs { notes } => {
                self.cache.put_mark(kind, layer, &matched(unmatched))?;
                Ok(Combined::Merged(notes_of(notes)))
            }
            RecordMerge::Merged { record, notes } => {
                if put_local(layers, ours.version, &record)?.is_none() {
                    return Ok(Combined::Skipped);
                }
                self.cache.put_mark(kind, layer, &matched(unmatched))?;
                Ok(Combined::Merged(notes_of(notes)))
            }
            RecordMerge::Unmergeable { reason } => Ok(Combined::Left(DivergedReason::Unmergeable(reason))),
        }
    }
}

/// The layer store of a bucket store: the local records, plus the bucket's branch layer records
/// that seed a branch's layer.
pub(super) struct BucketLayerStore {
    local: Arc<dyn LayerStore>,
    cache: Cache,
}

impl BucketLayerStore {
    pub(super) fn new(local: Arc<dyn LayerStore>, cache: Cache) -> Self {
        Self { local, cache }
    }
}

impl LayerStore for BucketLayerStore {
    fn get(&self, name: &str) -> Result<Option<LayerRecord>, Error> {
        self.local.get(name)
    }

    fn list(&self) -> Result<crate::store::LayerListing, Error> {
        self.local.list()
    }

    fn put(&self, record: LayerRecord) -> Result<LayerRecord, Error> {
        self.local.put(record)
    }

    fn remove(&self, name: &str) -> Result<LayerRecord, Error> {
        self.local.remove(name)
    }

    fn remove_seen(&self, seen: &LayerRecord) -> Result<LayerRecord, Error> {
        self.local.remove_seen(seen)
    }

    fn remove_branch(&self, name: &str) -> Result<LayerRecord, Error> {
        self.local.remove_branch(name)
    }

    fn branch_layers(&self) -> Result<BTreeSet<String>, Error> {
        self.local.branch_layers()
    }

    fn prune_orphans(&self, keep: &BTreeSet<String>) -> Result<crate::store::Pruned, Error> {
        self.local.prune_orphans(keep)
    }

    fn seed_from_remote(&self, source: &str) -> Result<Option<LayerRecord>, Error> {
        if crate::store::validate_layer_name(source).is_err() {
            return Ok(None);
        }
        match read_fetched(&self.cache, RecordKind::Layer, source)? {
            Some(Remote::Live(live)) => Ok(Some(*live.record)),
            Some(Remote::Unreadable { reason, .. }) => Err(Error::CorruptRecord { layer: source.to_owned(), reason }),
            Some(Remote::Gone { .. }) | None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::LayerOrigin;
    use cel_core::LifecycleState;

    fn record(version: u64) -> LayerRecord {
        LayerRecord {
            name: "plan".to_owned(),
            origin: LayerOrigin::Draft,
            state: LifecycleState::Drafting,
            changes: Default::default(),
            spec: None,
            spec_base: None,
            created_at: 1,
            updated_at: 1,
            narration: Default::default(),
            branches: Vec::new(),
            pushed: None,
            version,
        }
    }

    fn live(version: u64) -> Option<Remote> {
        let text = String::new();
        Some(Remote::Live(LiveRemote { version, record: Box::new(record(0)), text }))
    }

    fn entry(local: Option<u64>, mark: Option<(Option<&str>, u64, u64)>, remote: Option<Remote>) -> Entry {
        Entry {
            kind: RecordKind::Draft,
            layer: "plan".to_owned(),
            local: local.map(record),
            mark: mark.map(|(base, matched_local, matched_remote)| Mark {
                base: base.map(str::to_owned),
                matched_local,
                matched_remote,
            }),
            remote,
            unreadable: None,
        }
    }

    #[test]
    fn test_record_key_round_trips_and_refuses_strangers() {
        assert_eq!(record_key(RecordKind::Draft, "a/b", 3), "records/drafts/a%2Fb/v00000000000000000003/record.json");
        assert_eq!(
            parse_record_key("records/drafts/a%2Fb/v00000000000000000003/record.json"),
            Some((RecordKind::Draft, "a/b".to_owned(), 3))
        );
        assert_eq!(
            parse_record_key(&record_key(RecordKind::Layer, "plan", u64::MAX)),
            Some((RecordKind::Layer, "plan".to_owned(), u64::MAX))
        );
        for bad in [
            "records/other/plan/v1/record.json",
            "records/drafts/plan/v0/record.json",
            "records/drafts/plan/v3/record.json",
            "records/drafts/plan/v0000000000000000003/record.json",
            "records/drafts/plan/v000000000000000000003/record.json",
            "records/drafts/plan/v00000000000000000000/record.json",
            "records/drafts/plan/v0000000000000000000a/record.json",
            "records/drafts/plan/v+0000000000000000003/record.json",
            "records/drafts/plan/v-1/record.json",
            "records/drafts/plan/v00000000000000000001/spec.md",
            "records/drafts/plan/v00000000000000000001/record.json/extra",
            "records/drafts/plan/v00000000000000000001",
            "records/drafts/a/b/v00000000000000000001/record.json",
            "records/drafts/a%2fb/v00000000000000000001/record.json",
            "records/drafts/.hidden/v00000000000000000001/record.json",
            "states/plan.json",
        ] {
            assert_eq!(parse_record_key(bad), None, "{bad}");
        }
    }

    #[test]
    fn test_record_standing_follows_the_marked_versions() {
        let gone = |version| Some(Remote::Gone { version });
        let table = [
            ("never sent", entry(Some(1), None, None), Standing::Ahead),
            ("never sent, above a removal", entry(Some(1), None, gone(2)), Standing::Ahead),
            ("both created it", entry(Some(1), None, live(1)), Standing::Diverged),
            ("level", entry(Some(2), Some((Some("t"), 2, 3)), live(3)), Standing::Settled),
            ("changed here", entry(Some(3), Some((Some("t"), 2, 3)), live(3)), Standing::Ahead),
            ("changed there", entry(Some(2), Some((Some("t"), 2, 3)), live(4)), Standing::Behind),
            ("changed on both sides", entry(Some(3), Some((Some("t"), 2, 3)), live(4)), Standing::Diverged),
            ("dropped there, unchanged here", entry(Some(2), Some((Some("t"), 2, 3)), None), Standing::Settled),
            ("bucket lost it and numbers again", entry(Some(2), Some((Some("t"), 2, 5)), live(1)), Standing::Behind),
            ("bucket lost it, changed here", entry(Some(3), Some((Some("t"), 2, 5)), live(1)), Standing::Diverged),
            ("removed here, bucket numbers again", entry(None, Some((Some("t"), 2, 5)), live(1)), Standing::Diverged),
            ("dropped there, changed here", entry(Some(3), Some((Some("t"), 2, 3)), None), Standing::Ahead),
            ("removed here", entry(None, Some((Some("t"), 2, 3)), live(3)), Standing::Ahead),
            ("removed here, changed there", entry(None, Some((Some("t"), 2, 3)), live(4)), Standing::Diverged),
            ("removed on both sides", entry(None, Some((Some("t"), 2, 3)), gone(4)), Standing::Settled),
            ("removed here and sent", entry(None, Some((None, 0, 4)), gone(4)), Standing::Settled),
            ("only the bucket has it", entry(None, None, live(1)), Standing::Settled),
        ];
        for (what, entry, want) in table {
            assert_eq!(entry.standing(), want, "{what}");
        }
    }

    #[test]
    fn test_record_standing_reports_a_bucket_only_record_nobody_can_read() {
        let unreadable = Some(Remote::Unreadable { version: 1, reason: "no".to_owned() });
        assert_eq!(entry(None, None, unreadable).standing(), Standing::Diverged);
    }

    #[test]
    fn test_record_standing_never_sends_a_record_it_could_not_read() {
        let mut damaged = entry(None, Some((Some("t"), 2, 3)), live(3));
        damaged.unreadable = Some("the local record could not be read".to_owned());
        assert_eq!(damaged.standing(), Standing::Unreadable("the local record could not be read".to_owned()));
    }

    #[test]
    fn test_record_standing_never_sends_a_removed_branch_layer() {
        let mut retired = entry(None, Some((Some("t"), 2, 3)), live(3));
        retired.kind = RecordKind::Layer;
        assert_eq!(retired.standing(), Standing::Settled);
    }
}
