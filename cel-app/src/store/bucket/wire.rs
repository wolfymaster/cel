//! What the object-store backend writes into the bucket: the state of a branch's model, the
//! marker that replaces it when the model is deleted, the lock on a branch and one version of a
//! layer record.
//!
//! All four are canonical JSON: keys sorted at every level (the wire structs declare their fields
//! alphabetically), two-space indent, one trailing newline. Everything read is untrusted: a reader
//! refuses unknown keys, an unknown schema or version, a path that is not a plain `.cel/` path and
//! anything that is not what the protocol says it is, before a byte of it is used.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use xxhash_rust::xxh3::xxh3_64;

use super::client::ETag;
use crate::config::ModelLimits;
use crate::error::Error;
use crate::repo::check_repo_path;
use crate::store::describes::DescribesWire;
use crate::store::model_store::CEL_PREFIX;
use crate::store::{
    CelFiles, Describes, LayerOrigin, Lineage, LockId, LockOperation, LockVersion, Revision, Serial, StateMeta,
};

const STATE_SCHEMA: &str = "cel.store-state";
const STATE_VERSION: u32 = 1;
/// Of a state that describes the code of several repositories.
const STATE_VERSION_SEVERAL: u32 = 2;
const RECORD_SCHEMA: &str = "cel.store-record";
const RECORD_VERSION: u32 = 1;
const DIGEST_HEX_LEN: usize = 64;
/// The longest owner text a lock may carry; the owner is whatever the holder's login said.
const MAX_OWNER_BYTES: usize = 256;
/// Hex digits of the ETag hash in a revision.
const ETAG_HASH_HEX_LEN: usize = 16;

/// Why a stored object is refused. Carries no stored text: the reason alone is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WireError {
    Malformed,
    WrongSchema,
    UnsupportedVersion,
    BadLineage,
    BadSerial,
    BadDescribes,
    BadPath,
    BadDigest,
    TooManyFiles,
    TooDeep,
    BadLock,
    BadMarker,
    BadRecord,
}

impl WireError {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Malformed => "is not JSON of the expected shape (unknown or missing keys, or wrong types)",
            Self::WrongSchema => "has a schema this client does not read",
            Self::UnsupportedVersion => "has a version this client does not read",
            Self::BadLineage => "has a lineage that is not 32 lowercase hex digits",
            Self::BadSerial => "has a serial that is not a positive integer",
            Self::BadDescribes => "describes a commit or project that is not valid",
            Self::BadPath => "names a file that is not a plain .cel/ path",
            Self::BadDigest => "names a file by something that is not a SHA-256",
            Self::TooManyFiles => "names more files than a model may have",
            Self::TooDeep => "names a file nested deeper than a model may be",
            Self::BadLock => "holds a lock with an invalid id, operation, owner or expiry",
            Self::BadMarker => "is a deletion marker that does not say deleted: true",
            Self::BadRecord => "is a record version that is neither a record nor a removal",
        }
    }
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

/// A SHA-256 as 64 lowercase hex digits: the name of an object.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Digest(String);

impl Digest {
    pub(super) fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect())
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Digest {
    type Err = WireError;

    fn from_str(input: &str) -> Result<Self, WireError> {
        if input.len() != DIGEST_HEX_LEN || !input.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
            return Err(WireError::BadDigest);
        }
        Ok(Self(input.to_owned()))
    }
}

/// The version of a branch's model, as a `states/<branch>.json` pointer and its history object
/// say it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StoreState {
    pub(super) lineage: Lineage,
    pub(super) serial: Serial,
    pub(super) describes: Vec<Describes>,
    pub(super) files: BTreeMap<String, Digest>,
}

/// What replaces a pointer when its model is deleted: the lineage and serial it had, one serial up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Deletion {
    pub(super) lineage: Lineage,
    pub(super) serial: Serial,
}

/// What a `states/<branch>.json` pointer holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Pointer {
    Model(StoreState),
    Deleted(Deletion),
}

/// A lock on one branch. A released lock stays in the bucket and counts as no lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LockBody {
    pub(super) created_ms: u64,
    pub(super) expires_ms: u64,
    pub(super) id: LockId,
    pub(super) operation: LockOperation,
    /// Untrusted text.
    pub(super) owner: String,
    pub(super) released: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StateWire {
    describes: Option<DescribesWire>,
    files: BTreeMap<String, String>,
    lineage: String,
    schema: String,
    serial: u64,
    version: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkerWire {
    deleted: bool,
    lineage: String,
    schema: String,
    serial: u64,
    version: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LockWire {
    created_ms: u64,
    expires_ms: u64,
    id: String,
    operation: String,
    owner: String,
    released: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordWire {
    record: Option<serde_json::Value>,
    removed: bool,
    schema: String,
    spec: Option<String>,
    version: u32,
}

/// The namespace of a record in the bucket: a branch layer's record or a draft's. It is the
/// record's origin, which is why a record's name is `layers/<name>` or `drafts/<name>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum RecordKind {
    Layer,
    Draft,
}

impl RecordKind {
    pub(super) const ALL: [RecordKind; 2] = [RecordKind::Layer, RecordKind::Draft];

    /// The directory name, which is also the first half of a record's name.
    pub(super) fn dir(self) -> &'static str {
        match self {
            Self::Layer => "layers",
            Self::Draft => "drafts",
        }
    }

    pub(super) fn from_dir(dir: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.dir() == dir)
    }

    pub(super) fn of(origin: LayerOrigin) -> Self {
        match origin {
            LayerOrigin::Branch => Self::Layer,
            LayerOrigin::Draft => Self::Draft,
        }
    }

    pub(super) fn origin(self) -> LayerOrigin {
        match self {
            Self::Layer => LayerOrigin::Branch,
            Self::Draft => LayerOrigin::Draft,
        }
    }

    /// `layers/<layer>` or `drafts/<layer>`, as reports name a record.
    pub(super) fn record_name(self, layer: &str) -> String {
        format!("{}/{layer}", self.dir())
    }
}

/// One version of a layer record as `records/<kind>/<layer>/v<n>/record.json` holds it: the
/// record, or the removal that ended it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RecordBody {
    Live {
        /// The record's own JSON (`cel.layer-record`), checked by the record reader, not here.
        json: String,
        /// The object that holds the record's spec text, when it has one.
        spec: Option<Digest>,
    },
    Removed,
}

fn encode<T: Serialize>(wire: &T) -> Result<String, WireError> {
    serde_json::to_string_pretty(wire).map(|text| text + "\n").map_err(|_| WireError::Malformed)
}

fn check_header(schema: &str, version: u32, expected: u32) -> Result<(), WireError> {
    if schema != STATE_SCHEMA {
        return Err(WireError::WrongSchema);
    }
    if version != expected {
        return Err(WireError::UnsupportedVersion);
    }
    Ok(())
}

/// Version 2 only when a client that knows version 1 could not read the state.
fn state_version(describes: Option<&DescribesWire>) -> u32 {
    if describes.is_some_and(DescribesWire::is_several) { STATE_VERSION_SEVERAL } else { STATE_VERSION }
}

fn lineage_and_serial(lineage: &str, serial: u64) -> Result<(Lineage, Serial), WireError> {
    let lineage = lineage.parse::<Lineage>().map_err(|_| WireError::BadLineage)?;
    Ok((lineage, Serial::new(serial).map_err(|_| WireError::BadSerial)?))
}

impl StoreState {
    /// The state that describes `files` at `meta`.
    pub(super) fn of_model(files: &CelFiles, meta: &StateMeta) -> Self {
        Self {
            lineage: meta.lineage.clone(),
            serial: meta.serial,
            describes: meta.describes.clone(),
            files: files.iter().map(|(path, text)| (path.clone(), Digest::of(text.as_bytes()))).collect(),
        }
    }

    pub(super) fn meta(&self) -> StateMeta {
        StateMeta { lineage: self.lineage.clone(), serial: self.serial, describes: self.describes.clone() }
    }

    pub(super) fn encode(&self) -> Result<String, WireError> {
        let describes = DescribesWire::of(&self.describes);
        encode(&StateWire {
            version: state_version(describes.as_ref()),
            describes,
            files: self.files.iter().map(|(path, digest)| (path.clone(), digest.0.clone())).collect(),
            lineage: self.lineage.to_string(),
            schema: STATE_SCHEMA.to_owned(),
            serial: self.serial.get(),
        })
    }

    /// Reads a state, which is what a history object holds. A deletion marker is refused.
    pub(super) fn parse(bytes: &[u8], limits: &ModelLimits) -> Result<Self, WireError> {
        let wire: StateWire = serde_json::from_slice(bytes).map_err(|_| WireError::Malformed)?;
        check_header(&wire.schema, wire.version, state_version(wire.describes.as_ref()))?;
        let (lineage, serial) = lineage_and_serial(&wire.lineage, wire.serial)?;
        let describes =
            wire.describes.map_or_else(|| Ok(Vec::new()), DescribesWire::read).map_err(|_| WireError::BadDescribes)?;
        limits.check_count(wire.files.len()).map_err(|_| WireError::TooManyFiles)?;
        let mut files = BTreeMap::new();
        for (path, digest) in wire.files {
            check_repo_path(&path).map_err(|_| WireError::BadPath)?;
            if !path.starts_with(CEL_PREFIX) {
                return Err(WireError::BadPath);
            }
            if path.matches('/').count() > limits.max_depth {
                return Err(WireError::TooDeep);
            }
            files.insert(path, digest.parse()?);
        }
        Ok(Self { lineage, serial, describes, files })
    }
}

impl Deletion {
    pub(super) fn encode(&self) -> Result<String, WireError> {
        encode(&MarkerWire {
            deleted: true,
            lineage: self.lineage.to_string(),
            schema: STATE_SCHEMA.to_owned(),
            serial: self.serial.get(),
            version: STATE_VERSION,
        })
    }
}

impl Pointer {
    /// Reads the bytes of a `states/<branch>.json` pointer: a state, or the marker a deletion left.
    pub(super) fn parse(bytes: &[u8], limits: &ModelLimits) -> Result<Self, WireError> {
        if let Ok(marker) = serde_json::from_slice::<MarkerWire>(bytes) {
            check_header(&marker.schema, marker.version, STATE_VERSION)?;
            if !marker.deleted {
                return Err(WireError::BadMarker);
            }
            let (lineage, serial) = lineage_and_serial(&marker.lineage, marker.serial)?;
            return Ok(Self::Deleted(Deletion { lineage, serial }));
        }
        StoreState::parse(bytes, limits).map(Self::Model)
    }
}

impl LockBody {
    pub(super) fn encode(&self) -> Result<String, WireError> {
        encode(&LockWire {
            created_ms: self.created_ms,
            expires_ms: self.expires_ms,
            id: self.id.to_string(),
            operation: self.operation.to_string(),
            owner: self.owner.clone(),
            released: self.released,
        })
    }

    pub(super) fn parse(bytes: &[u8]) -> Result<Self, WireError> {
        let wire: LockWire = serde_json::from_slice(bytes).map_err(|_| WireError::Malformed)?;
        if wire.owner.len() > MAX_OWNER_BYTES || wire.expires_ms < wire.created_ms {
            return Err(WireError::BadLock);
        }
        Ok(Self {
            created_ms: wire.created_ms,
            expires_ms: wire.expires_ms,
            id: wire.id.parse().map_err(|_| WireError::BadLock)?,
            operation: wire.operation.parse().map_err(|_| WireError::BadLock)?,
            owner: wire.owner,
            released: wire.released,
        })
    }
}

impl RecordBody {
    /// The text of a version holding the record `json` (the text of `record_to_json`) whose spec
    /// is the object `spec`.
    pub(super) fn encode_live(json: &str, spec: Option<&Digest>) -> Result<String, WireError> {
        let record = serde_json::from_str(json).map_err(|_| WireError::Malformed)?;
        encode(&RecordWire {
            record: Some(record),
            removed: false,
            schema: RECORD_SCHEMA.to_owned(),
            spec: spec.map(|digest| digest.0.clone()),
            version: RECORD_VERSION,
        })
    }

    /// The text of the version that removes a record.
    pub(super) fn encode_removed() -> Result<String, WireError> {
        encode(&RecordWire {
            record: None,
            removed: true,
            schema: RECORD_SCHEMA.to_owned(),
            spec: None,
            version: RECORD_VERSION,
        })
    }

    pub(super) fn parse(bytes: &[u8]) -> Result<Self, WireError> {
        let wire: RecordWire = serde_json::from_slice(bytes).map_err(|_| WireError::Malformed)?;
        if wire.schema != RECORD_SCHEMA {
            return Err(WireError::WrongSchema);
        }
        if wire.version != RECORD_VERSION {
            return Err(WireError::UnsupportedVersion);
        }
        match (wire.removed, wire.record, wire.spec) {
            (true, None, None) => Ok(Self::Removed),
            (false, Some(record), spec) => Ok(Self::Live {
                json: serde_json::to_string(&record).map_err(|_| WireError::Malformed)?,
                spec: spec.map(|digest| digest.parse()).transpose()?,
            }),
            _ => Err(WireError::BadRecord),
        }
    }
}

/// The revision of the model whose pointer has `etag` and holds a state with `serial`:
/// `<serial>-<16 hex digits of xxh3-64 of the ETag>`. An ETag carries quotes and characters a
/// revision refuses, and the serial in front keeps two versions of one lineage apart whatever the
/// server does with ETags.
pub(super) fn revision_of(serial: Serial, etag: &ETag) -> Result<Revision, Error> {
    format!("{serial}-{}", etag_hash(etag)).parse()
}

fn etag_hash(etag: &ETag) -> String {
    format!("{:0width$x}", xxh3_64(etag.as_str().as_bytes()), width = ETAG_HASH_HEX_LEN)
}

/// The serial a revision made by `revision_of` starts with; `None` for any other text.
pub(super) fn serial_of_revision(revision: &Revision) -> Option<Serial> {
    let (serial, hash) = revision.as_str().split_once('-')?;
    if hash.len() != ETAG_HASH_HEX_LEN || !hash.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
        return None;
    }
    Serial::new(serial.parse().ok()?).ok()
}

/// A lock's version: the hash of the ETag the server gave the lock object.
pub(super) fn lock_version_of(etag: &ETag) -> Result<LockVersion, Error> {
    etag_hash(etag).parse()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> ModelLimits {
        ModelLimits::default()
    }

    const LINEAGE: &str = "0123456789abcdef0123456789abcdef";
    const COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const GUIDE: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    fn state_text(extra: &str, files: &str) -> String {
        format!(
            "{{\"describes\":null,\"files\":{{{files}}},\"lineage\":\"{LINEAGE}\",\"schema\":\"cel.store-state\",\
             \"serial\":3,\"version\":1{extra}}}"
        )
    }

    fn good_files() -> String {
        format!("\".cel/guide.md\":\"{GUIDE}\"")
    }

    #[test]
    fn test_wire_state_encodes_canonically_and_round_trips() {
        let files: CelFiles = [(".cel/guide.md".to_owned(), "hello".to_owned())].into();
        let project = "example.com/o/r".parse().unwrap();
        let meta = StateMeta {
            lineage: LINEAGE.parse().unwrap(),
            serial: Serial::new(7).unwrap(),
            describes: vec![Describes::new(project, COMMIT).unwrap()],
        };
        let state = StoreState::of_model(&files, &meta);
        let text = state.encode().unwrap();
        let want = format!(
            "{{\n  \"describes\": {{\n    \"commit\": \"{COMMIT}\",\n    \"project\": \"example.com/o/r\"\n  }},\n  \
             \"files\": {{\n    \".cel/guide.md\": \"{GUIDE}\"\n  }},\n  \"lineage\": \"{LINEAGE}\",\n  \
             \"schema\": \"cel.store-state\",\n  \"serial\": 7,\n  \"version\": 1\n}}\n"
        );
        assert_eq!(text, want);
        assert_eq!(StoreState::parse(text.as_bytes(), &limits()).unwrap(), state);
        assert_eq!(state.meta(), meta);
        assert_eq!(Pointer::parse(text.as_bytes(), &limits()).unwrap(), Pointer::Model(state));
    }

    #[test]
    fn test_wire_state_of_several_repositories_is_version_2() {
        let at = |project: &str| Describes::new(project.parse().unwrap(), COMMIT).unwrap();
        let meta = StateMeta {
            lineage: LINEAGE.parse().unwrap(),
            serial: Serial::new(7).unwrap(),
            describes: vec![at("h/o/api"), at("h/o/web")],
        };
        let text = StoreState::of_model(&CelFiles::new(), &meta).encode().unwrap();
        assert!(text.contains("\"version\": 2"), "{text}");
        assert_eq!(StoreState::parse(text.as_bytes(), &limits()).unwrap().meta(), meta);
        for (what, bad, want) in [
            ("a list in version 1", text.replace("\"version\": 2", "\"version\": 1"), WireError::UnsupportedVersion),
            ("out of order", text.replace("h/o/api", "h/o/zoo"), WireError::BadDescribes),
        ] {
            assert_eq!(StoreState::parse(bad.as_bytes(), &limits()), Err(want), "{what}");
        }
    }

    #[test]
    fn test_wire_deletion_marker_encodes_canonically_and_parses_as_a_pointer() {
        let marker = Deletion { lineage: LINEAGE.parse().unwrap(), serial: Serial::new(4).unwrap() };
        let text = marker.encode().unwrap();
        let want = format!(
            "{{\n  \"deleted\": true,\n  \"lineage\": \"{LINEAGE}\",\n  \"schema\": \"cel.store-state\",\n  \
             \"serial\": 4,\n  \"version\": 1\n}}\n"
        );
        assert_eq!(text, want);
        assert_eq!(Pointer::parse(text.as_bytes(), &limits()).unwrap(), Pointer::Deleted(marker));
        assert_eq!(StoreState::parse(text.as_bytes(), &limits()), Err(WireError::Malformed), "not a history state");
    }

    #[test]
    fn test_wire_state_refuses_what_is_not_a_state() {
        let good_files = good_files();
        let table = [
            ("unknown key", state_text(",\"extra\":1", &good_files), WireError::Malformed),
            ("not json", "nope".to_owned(), WireError::Malformed),
            ("empty", String::new(), WireError::Malformed),
            ("wrong schema", state_text("", &good_files).replace("cel.store-state", "other"), WireError::WrongSchema),
            (
                "other version",
                state_text("", &good_files).replace("\"version\":1", "\"version\":2"),
                WireError::UnsupportedVersion,
            ),
            ("short lineage", state_text("", &good_files).replace(LINEAGE, "abc"), WireError::BadLineage),
            (
                "upper lineage",
                state_text("", &good_files).replace(LINEAGE, &LINEAGE.to_uppercase()),
                WireError::BadLineage,
            ),
            ("serial zero", state_text("", &good_files).replace("\"serial\":3", "\"serial\":0"), WireError::BadSerial),
            ("outside .cel", state_text("", &format!("\"src/a.rs\":\"{GUIDE}\"")), WireError::BadPath),
            ("dot dot", state_text("", &format!("\".cel/../x\":\"{GUIDE}\"")), WireError::BadPath),
            ("absolute", state_text("", &format!("\"/.cel/x\":\"{GUIDE}\"")), WireError::BadPath),
            ("backslash", state_text("", &format!("\".cel\\\\x\":\"{GUIDE}\"")), WireError::BadPath),
            ("short digest", state_text("", "\".cel/a\":\"abc\""), WireError::BadDigest),
            ("upper digest", state_text("", &format!("\".cel/a\":\"{}\"", GUIDE.to_uppercase())), WireError::BadDigest),
            (
                "bad commit",
                state_text("", &good_files).replace("null", "{\"commit\":\"zz\",\"project\":\"h/o/r\"}"),
                WireError::BadDescribes,
            ),
            (
                "describes key",
                state_text("", &good_files).replace("null", "{\"commit\":\"\",\"project\":\"h\",\"x\":1}"),
                WireError::Malformed,
            ),
        ];
        for (what, text, want) in table {
            assert_eq!(StoreState::parse(text.as_bytes(), &limits()), Err(want), "{what}");
        }
    }

    #[test]
    fn test_wire_state_refuses_a_model_past_the_limits() {
        let text = state_text("", &format!("\".cel/a\":\"{GUIDE}\",\".cel/b\":\"{GUIDE}\""));
        let few = ModelLimits { max_files: 1, ..limits() };
        assert_eq!(StoreState::parse(text.as_bytes(), &few), Err(WireError::TooManyFiles));
        let deep = state_text("", &format!("\".cel/a/b/c\":\"{GUIDE}\""));
        let shallow = ModelLimits { max_depth: 2, ..limits() };
        assert_eq!(StoreState::parse(deep.as_bytes(), &shallow), Err(WireError::TooDeep));
        assert!(StoreState::parse(deep.as_bytes(), &limits()).is_ok());
    }

    #[test]
    fn test_wire_pointer_refuses_a_marker_that_does_not_delete() {
        let text = format!(
            "{{\"deleted\":false,\"lineage\":\"{LINEAGE}\",\"schema\":\"cel.store-state\",\"serial\":2,\"version\":1}}"
        );
        assert_eq!(Pointer::parse(text.as_bytes(), &limits()), Err(WireError::BadMarker));
        let extra = text.replace("false", "true").replace("\"version\":1", "\"version\":1,\"x\":0");
        assert_eq!(Pointer::parse(extra.as_bytes(), &limits()), Err(WireError::Malformed));
    }

    fn lock(owner: &str) -> LockBody {
        LockBody {
            created_ms: 1_700_000_000_000,
            expires_ms: 1_700_000_300_000,
            id: "0123456789abcdef0123456789abcdef".parse().unwrap(),
            operation: LockOperation::Push,
            owner: owner.to_owned(),
            released: false,
        }
    }

    #[test]
    fn test_wire_lock_encodes_canonically_and_round_trips() {
        let body = lock("ada");
        let text = body.encode().unwrap();
        let want = "{\n  \"created_ms\": 1700000000000,\n  \"expires_ms\": 1700000300000,\n  \
                    \"id\": \"0123456789abcdef0123456789abcdef\",\n  \"operation\": \"push\",\n  \
                    \"owner\": \"ada\",\n  \"released\": false\n}\n";
        assert_eq!(text, want);
        assert_eq!(LockBody::parse(text.as_bytes()).unwrap(), body);
    }

    #[test]
    fn test_wire_lock_refuses_what_is_not_a_lock() {
        let base = lock("ada").encode().unwrap();
        let long_owner = lock(&"x".repeat(MAX_OWNER_BYTES + 1)).encode().unwrap();
        let table = [
            ("unknown key", base.replace("\"released\"", "\"extra\": 1,\n  \"released\""), WireError::Malformed),
            ("missing released", base.replace(",\n  \"released\": false", ""), WireError::Malformed),
            ("bad id", base.replace("0123456789abcdef0123456789abcdef", "nope"), WireError::BadLock),
            ("bad operation", base.replace("push", "rebase"), WireError::BadLock),
            ("long owner", long_owner, WireError::BadLock),
            ("expires before it was created", base.replace("1700000300000", "1699999999999"), WireError::BadLock),
            ("negative time", base.replace("1700000000000", "-1"), WireError::Malformed),
        ];
        for (what, text, want) in table {
            assert_eq!(LockBody::parse(text.as_bytes()), Err(want), "{what}");
        }
        assert!(
            LockBody::parse(lock("tab\there \u{202e}").encode().unwrap().as_bytes()).is_ok(),
            "owner text is shown escaped, not refused"
        );
    }

    #[test]
    fn test_wire_revision_carries_the_serial_and_changes_with_the_etag() {
        let (one, two) = (ETag::from_cached("\"abc\""), ETag::from_cached("\"abd\""));
        let serial = Serial::new(12).unwrap();
        let revision = revision_of(serial, &one).unwrap();
        assert!(revision.as_str().starts_with("12-") && revision.as_str().len() == 3 + ETAG_HASH_HEX_LEN, "{revision}");
        assert_eq!(serial_of_revision(&revision), Some(serial));
        assert_ne!(revision, revision_of(serial, &two).unwrap());
        assert_ne!(revision, revision_of(Serial::new(13).unwrap(), &one).unwrap());
        for other in ["s3", "3-xyz", "0-0123456789abcdef", "3-0123456789ABCDEF", "x-0123456789abcdef"] {
            assert_eq!(serial_of_revision(&other.parse().unwrap()), None, "{other}");
        }
    }

    #[test]
    fn test_wire_digest_is_the_sha256_in_lowercase_hex() {
        assert_eq!(Digest::of(b"hello").as_str(), GUIDE);
        assert!(GUIDE.parse::<Digest>().is_ok());
        for bad in ["", "abc", &GUIDE.to_uppercase(), &format!("{GUIDE}0")] {
            assert_eq!(bad.parse::<Digest>(), Err(WireError::BadDigest), "{bad}");
        }
    }

    #[test]
    fn test_wire_record_encodes_canonically_and_round_trips() {
        let json = "{\"name\":\"plan\"}";
        let spec = Digest::of(b"spec");
        let live = RecordBody::encode_live(json, Some(&spec)).unwrap();
        let want = format!(
            "{{\n  \"record\": {{\n    \"name\": \"plan\"\n  }},\n  \"removed\": false,\n  \
             \"schema\": \"cel.store-record\",\n  \"spec\": \"{}\",\n  \"version\": 1\n}}\n",
            spec.as_str()
        );
        assert_eq!(live, want);
        assert_eq!(
            RecordBody::parse(live.as_bytes()).unwrap(),
            RecordBody::Live { json: json.to_owned(), spec: Some(spec) }
        );
        let removed = RecordBody::encode_removed().unwrap();
        assert_eq!(RecordBody::parse(removed.as_bytes()).unwrap(), RecordBody::Removed);
    }

    #[test]
    fn test_wire_record_refuses_what_is_not_a_record_version() {
        let live = RecordBody::encode_live("{}", None).unwrap();
        let removed = RecordBody::encode_removed().unwrap();
        let table = [
            ("unknown key", live.replace("\"removed\"", "\"extra\": 1,\n  \"removed\""), WireError::Malformed),
            ("not json", "nope".to_owned(), WireError::Malformed),
            ("wrong schema", live.replace("cel.store-record", "other"), WireError::WrongSchema),
            ("other version", live.replace("\"version\": 1", "\"version\": 2"), WireError::UnsupportedVersion),
            ("removed with a record", live.replace("\"removed\": false", "\"removed\": true"), WireError::BadRecord),
            ("live without a record", removed.replace("\"removed\": true", "\"removed\": false"), WireError::BadRecord),
            (
                "removed with a spec",
                removed.replace("\"spec\": null", &format!("\"spec\": \"{}\"", Digest::of(b"x").as_str())),
                WireError::BadRecord,
            ),
            (
                "short spec digest",
                RecordBody::encode_live("{}", None).unwrap().replace("\"spec\": null", "\"spec\": \"abc\""),
                WireError::BadDigest,
            ),
        ];
        for (what, text, want) in table {
            assert_eq!(RecordBody::parse(text.as_bytes()), Err(want), "{what}");
        }
    }
}
