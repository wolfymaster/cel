use std::collections::BTreeMap;

use canvas_core::{Conventions, EngineId, Model, Ref, RuleDef, RuleName};

use crate::error::Error;
use crate::predicate::PredicateEngine;

/// What an engine flags: one element, for one rule. Wording, severity and invariant are attached
/// by the caller, so engines stay free of presentation.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Hit {
    pub rule: RuleName,
    pub element: Ref,
}

/// A way of evaluating rules, identified by the `engine` field of a rule file.
pub trait RuleEngine: Send + Sync {
    fn id(&self) -> &EngineId;

    /// Evaluates every rule in `rules` over `model`. Each rule is one this engine's id names.
    /// Fails when a rule's spec is one the engine cannot evaluate; a model that breaks a rule is
    /// not a failure, it yields hits.
    fn run(&self, model: &Model, conventions: &Conventions, rules: &[&RuleDef]) -> Result<Vec<Hit>, Error>;
}

/// Engines keyed by their id.
#[derive(Default)]
pub struct EngineRegistry {
    engines: BTreeMap<EngineId, Box<dyn RuleEngine>>,
}

impl EngineRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// A registry holding the built-in predicate engine.
    pub fn with_defaults() -> Result<Self, Error> {
        let mut registry = Self::new();
        registry.register(Box::new(PredicateEngine::new()?))?;
        Ok(registry)
    }

    /// Fails with `DuplicateEngine` when an engine with the same id is already registered.
    pub fn register(&mut self, engine: Box<dyn RuleEngine>) -> Result<(), Error> {
        let id = engine.id().clone();
        if self.engines.contains_key(&id) {
            return Err(Error::DuplicateEngine(id));
        }
        self.engines.insert(id, engine);
        Ok(())
    }

    /// Fails with `UnknownEngine` rather than skipping rules whose engine is missing.
    pub fn get(&self, id: &EngineId) -> Result<&dyn RuleEngine, Error> {
        self.engines.get(id).map(|engine| &**engine).ok_or_else(|| Error::UnknownEngine(id.clone()))
    }
}
