//! Garbage collection of abandoned drafts: the one place the object-store backend deletes record
//! versions and spec objects. Everything else only ever creates.
//!
//! A draft is collected when its newest version is a record in the `Abandoned` state whose
//! `updated_at` is older than the cutoff. Its versions go oldest first and the newest last, so a
//! run that stops half way leaves a record that is still abandoned and still collectable, never an
//! older live version showing through. Each spec object it names then goes, unless the newest
//! version of a record that stays names it too. Deleting what is already gone is success, so a
//! rerun finishes any layer a failure left behind.
//!
//! Branch layers are never collected: their records seed a branch's layer for every teammate and
//! belong to no one pull request. A copy of a collected draft that a developer still holds locally
//! is sent again by their next push, abandoned and old, and the next collection takes it again.

use std::collections::{BTreeMap, BTreeSet};

use super::records::{RECORDS_DIR, parse_record_key, record_key};
use super::store::{BucketStore, object_key};
use super::wire::{Digest, RecordBody, RecordKind};
use crate::error::Error;
use crate::store::layers::{LayerRecord, record_from_files};
use crate::store::remote::{GcLayer, LayerGcConfig, LayerGcReport};
use cel_core::LifecycleState;

/// A draft the collection has decided to delete.
struct Doomed {
    name: String,
    /// Ascending, so deleting in order removes the newest last.
    versions: Vec<u64>,
}

impl BucketStore {
    pub(super) fn gc_abandoned_drafts(&self, config: &LayerGcConfig, dry_run: bool) -> Result<LayerGcReport, Error> {
        let mut versions: BTreeMap<(RecordKind, String), Vec<u64>> = BTreeMap::new();
        for entry in self.bucket()?.list(RECORDS_DIR)? {
            if let Some((kind, layer, version)) = parse_record_key(&entry.key) {
                versions.entry((kind, layer)).or_default().push(version);
            }
        }
        let age = u64::try_from(config.older_than.as_millis()).unwrap_or(u64::MAX);
        let cutoff = self.now_millis().saturating_sub(age);
        let mut report = LayerGcReport { dry_run, ..LayerGcReport::default() };
        let mut doomed = Vec::new();
        let mut kept_specs = BTreeSet::new();
        for ((kind, layer), mut layer_versions) in versions {
            layer_versions.sort_unstable();
            let Some(&newest) = layer_versions.last() else {
                continue;
            };
            let Some(read) = self.read_version(kind, &layer, newest, &mut report)? else {
                continue;
            };
            let collectable = kind == RecordKind::Draft
                && read.record.state == LifecycleState::Abandoned
                && read.record.updated_at <= cutoff;
            if collectable {
                doomed.push(Doomed { name: layer, versions: layer_versions });
            } else {
                kept_specs.extend(read.spec);
            }
        }
        for draft in doomed {
            match self.collect(&draft, &kept_specs, dry_run) {
                Ok(layer) => report.removed.push(layer),
                Err(e) => report.failed.push((draft.name, e.to_string())),
            }
        }
        report.removed.sort_by(|a, b| a.name.cmp(&b.name));
        report.failed.sort();
        report.unreadable.sort();
        Ok(report)
    }

    /// The record `version` of `layer` holds and the spec object it names. `None` when the version
    /// is gone since the listing, removes the record, or is not readable (which `report` then
    /// names). The bucket failing is an error: nothing can be decided without it.
    fn read_version(
        &self,
        kind: RecordKind,
        layer: &str,
        version: u64,
        report: &mut LayerGcReport,
    ) -> Result<Option<VersionRead>, Error> {
        let key = record_key(kind, layer, version);
        let Some(got) = self.bucket()?.get(&key)? else {
            return Ok(None);
        };
        let mut unreadable = |reason: String| report.unreadable.push((kind.record_name(layer), reason));
        match RecordBody::parse(&got.bytes) {
            Ok(RecordBody::Removed) => Ok(None),
            Ok(RecordBody::Live { json, spec }) => match record_from_files(layer, json.as_bytes(), None) {
                Ok(record) => Ok(Some(VersionRead { record, spec })),
                Err(e) => {
                    unreadable(e.to_string());
                    Ok(None)
                }
            },
            Err(e) => {
                unreadable(format!("version {version} {}", e.reason()));
                Ok(None)
            }
        }
    }

    fn collect(&self, draft: &Doomed, kept_specs: &BTreeSet<Digest>, dry_run: bool) -> Result<GcLayer, Error> {
        let mut specs = BTreeSet::new();
        for version in &draft.versions {
            let key = record_key(RecordKind::Draft, &draft.name, *version);
            let spec = self.bucket()?.get(&key)?.and_then(|got| match RecordBody::parse(&got.bytes) {
                Ok(RecordBody::Live { spec, .. }) => spec,
                Ok(RecordBody::Removed) | Err(_) => None,
            });
            specs.extend(spec);
        }
        specs.retain(|digest| !kept_specs.contains(digest));
        if !dry_run {
            for version in &draft.versions {
                self.bucket()?.remove(&record_key(RecordKind::Draft, &draft.name, *version))?;
            }
            for digest in &specs {
                self.bucket()?.remove(&object_key(digest))?;
            }
        }
        Ok(GcLayer { name: draft.name.clone(), versions: draft.versions.len(), objects: specs.len() })
    }
}

struct VersionRead {
    record: LayerRecord,
    spec: Option<Digest>,
}
