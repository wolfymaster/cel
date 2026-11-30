//! Rule packs: a named, versioned set of rule files. A pack is a directory holding `pack.json`
//! (this module's `PackDef`) and `rules/<name>.json`; a model pins the packs it relies on by name
//! and exact version in `cel.json`. Resolving a pin to a directory is the caller's job.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::rules::{PackName, RuleName};

/// The only pack manifest format this build reads.
pub const PACK_FORMAT: u32 = 1;

/// `MAJOR.MINOR.PATCH`. Pins match a pack's version exactly: the numbers carry no range semantics,
/// so a pack bump is always a visible edit to the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
#[schemars(with = "String")]
pub struct PackVersion {
    major: u32,
    minor: u32,
    patch: u32,
}

impl FromStr for PackVersion {
    type Err = Error;

    fn from_str(raw: &str) -> Result<Self, Error> {
        let bad = || Error::InvalidPackVersion(raw.to_owned());
        let number = |part: &str| {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(bad());
            }
            part.parse().map_err(|_| bad())
        };
        let mut parts = raw.split('.');
        let (Some(major), Some(minor), Some(patch), None) = (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(bad());
        };
        Ok(Self { major: number(major)?, minor: number(minor)?, patch: number(patch)? })
    }
}

impl TryFrom<String> for PackVersion {
    type Error = Error;

    fn try_from(raw: String) -> Result<Self, Error> {
        raw.parse()
    }
}

impl From<PackVersion> for String {
    fn from(version: PackVersion) -> Self {
        version.to_string()
    }
}

impl fmt::Display for PackVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// A model's dependency on a pack, as written in the manifest's `rule_packs`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PackPin {
    pub name: PackName,
    pub version: PackVersion,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PackFields {
    format: u32,
    name: PackName,
    version: PackVersion,
    rules: Vec<RuleName>,
}

/// A validated `pack.json`: the pack's identity and the rules it ships.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackDef {
    name: PackName,
    version: PackVersion,
    rules: Vec<RuleName>,
}

impl PackDef {
    /// Parses and validates a pack manifest. `path` only labels errors. Fails with
    /// `UnsupportedPackFormat` for another format number, `EmptyPack` for a pack with no rules and
    /// `DuplicatePackRule` for a rule listed twice.
    pub fn from_json(path: &str, text: &str) -> Result<Self, Error> {
        let fields: PackFields =
            serde_json::from_str(text).map_err(|e| Error::BadJson { path: path.to_owned(), reason: e.to_string() })?;
        if fields.format != PACK_FORMAT {
            return Err(Error::UnsupportedPackFormat(fields.format));
        }
        if fields.rules.is_empty() {
            return Err(Error::EmptyPack(fields.name));
        }
        let mut seen = BTreeSet::new();
        if let Some(twice) = fields.rules.iter().find(|rule| !seen.insert(*rule)) {
            return Err(Error::DuplicatePackRule(fields.name, twice.clone()));
        }
        Ok(Self { name: fields.name, version: fields.version, rules: fields.rules })
    }

    pub fn name(&self) -> &PackName {
        &self.name
    }

    pub fn version(&self) -> PackVersion {
        self.version
    }

    /// The rules the pack ships, in the order its manifest lists them.
    pub fn rules(&self) -> &[RuleName] {
        &self.rules
    }
}
