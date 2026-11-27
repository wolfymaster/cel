use std::collections::BTreeMap;
use std::collections::btree_map;
use std::fmt;
use std::str::FromStr;

use canvas_core::Id;
use serde::{Deserialize, Serialize};

use crate::error::Error;

/// What an id is attached to: a module (repo-relative path) or an exported symbol in one.
/// Persisted as `path` or `path#symbol`; symbol names are identifiers, so the last `#` splits.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum ElementKey {
    Module(String),
    Symbol { module: String, name: String },
}

impl ElementKey {
    pub fn module(path: impl Into<String>) -> Self {
        Self::Module(path.into())
    }

    pub fn symbol(module: impl Into<String>, name: impl Into<String>) -> Self {
        Self::Symbol { module: module.into(), name: name.into() }
    }

    /// The module path this key lives in.
    pub fn module_path(&self) -> &str {
        match self {
            Self::Module(path) | Self::Symbol { module: path, .. } => path,
        }
    }
}

impl fmt::Display for ElementKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Module(path) => f.write_str(path),
            Self::Symbol { module, name } => write!(f, "{module}#{name}"),
        }
    }
}

impl FromStr for ElementKey {
    type Err = Error;

    fn from_str(raw: &str) -> Result<Self, Error> {
        let bad = || Error::BadElementKey(raw.to_string());
        match raw.rfind('#') {
            None if raw.is_empty() => Err(bad()),
            None => Ok(Self::Module(raw.to_string())),
            Some(0) => Err(bad()),
            Some(at) if at + 1 == raw.len() => Err(bad()),
            Some(at) => Ok(Self::Symbol { module: raw[..at].to_string(), name: raw[at + 1..].to_string() }),
        }
    }
}

impl TryFrom<String> for ElementKey {
    type Error = Error;

    fn try_from(raw: String) -> Result<Self, Error> {
        raw.parse()
    }
}

impl From<ElementKey> for String {
    fn from(key: ElementKey) -> Self {
        key.to_string()
    }
}

/// The persisted map from code element to its stable id. Ids are never derived from names.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct IdMap(BTreeMap<ElementKey, Id>);

impl IdMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, key: &ElementKey) -> Option<&Id> {
        self.0.get(key)
    }

    pub fn insert(&mut self, key: ElementKey, id: Id) -> Option<Id> {
        self.0.insert(key, id)
    }

    pub fn iter(&self) -> btree_map::Iter<'_, ElementKey, Id> {
        self.0.iter()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The key currently holding `id`, if any.
    pub fn key_of(&self, id: &Id) -> Option<&ElementKey> {
        self.0.iter().find(|(_, held)| *held == id).map(|(key, _)| key)
    }

    /// Fails when two keys share an id; a deserialized map is not trusted until this passes.
    pub fn validate(&self) -> Result<(), Error> {
        let mut seen: BTreeMap<&Id, &ElementKey> = BTreeMap::new();
        for (key, id) in &self.0 {
            if let Some(first) = seen.insert(id, key) {
                return Err(Error::DuplicateId { id: id.to_string(), first: first.clone(), second: key.clone() });
            }
        }
        Ok(())
    }
}

/// Where new ids come from. The host supplies the real generator; callers keep one source across
/// reconciliations so ids never repeat.
pub trait IdSource {
    fn next_id(&mut self) -> Result<Id, Error>;
}

/// Deterministic `n1`, `n2`, ... ids for tests and examples.
#[derive(Clone, Debug)]
pub struct CounterIds {
    next: u64,
}

impl CounterIds {
    pub fn starting_at(next: u64) -> Self {
        Self { next }
    }
}

impl IdSource for CounterIds {
    fn next_id(&mut self) -> Result<Id, Error> {
        let id = Id::new(format!("n{}", self.next))?;
        self.next = self.next.checked_add(1).ok_or(Error::IdExhausted)?;
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_element_key_round_trips() {
        let cases = [
            ("src/a.ts", ElementKey::module("src/a.ts")),
            ("src/a.ts#login", ElementKey::symbol("src/a.ts", "login")),
            ("src/a b/é.ts#default", ElementKey::symbol("src/a b/é.ts", "default")),
        ];
        for (raw, key) in cases {
            assert_eq!(raw.parse::<ElementKey>().unwrap(), key, "{raw}");
            assert_eq!(key.to_string(), raw);
        }
    }

    #[test]
    fn test_element_key_rejects_malformed() {
        for raw in ["", "#x", "a.ts#"] {
            assert!(matches!(raw.parse::<ElementKey>(), Err(Error::BadElementKey(_))), "{raw:?}");
        }
    }

    #[test]
    fn test_id_map_serde_and_duplicates() {
        let mut map = IdMap::new();
        let mut ids = CounterIds::starting_at(1);
        map.insert(ElementKey::module("a.ts"), ids.next_id().unwrap());
        map.insert(ElementKey::symbol("a.ts", "f"), ids.next_id().unwrap());
        let json = serde_json::to_string(&map).unwrap();
        assert_eq!(json, r#"{"a.ts":"n1","a.ts#f":"n2"}"#);
        assert_eq!(serde_json::from_str::<IdMap>(&json).unwrap(), map);

        let dup: IdMap = serde_json::from_str(r#"{"a.ts":"n1","b.ts":"n1"}"#).unwrap();
        assert!(matches!(dup.validate(), Err(Error::DuplicateId { .. })));
    }

    #[test]
    fn test_counter_ids_overflow_fails() {
        let mut ids = CounterIds::starting_at(u64::MAX);
        assert!(matches!(ids.next_id(), Err(Error::IdExhausted)));
    }
}
