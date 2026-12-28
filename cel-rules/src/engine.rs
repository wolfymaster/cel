use std::collections::BTreeMap;
use std::path::PathBuf;

use cel_core::{CodeScope, Conventions, EngineId, Model, Ref, RuleDef, RuleName, RuleSpec};

use crate::error::Error;
use crate::imports::{IMPORTS_ENGINE, ImportEngine};
use crate::predicate::{PREDICATE_ENGINE, PredicateEngine};

/// What an engine flags for one rule: a model element, or (for engines that read source files) a
/// place in the code with no element of its own. Wording, severity and invariant are attached by
/// the caller, so engines stay free of presentation.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Hit {
    pub rule: RuleName,
    pub element: Option<Ref>,
    /// Where and what, appended to the rule's message so several hits on one element stay apart.
    pub detail: Option<String>,
}

impl Hit {
    pub fn on_element(rule: RuleName, element: Ref) -> Self {
        Self { rule, element: Some(element), detail: None }
    }
}

/// A way of evaluating rules, identified by the `engine` field of a rule file.
pub trait RuleEngine: Send + Sync {
    fn id(&self) -> &EngineId;

    /// Evaluates every rule in `rules` over `model`. Each rule is one this engine's id names.
    /// Fails when a rule's spec is one the engine cannot evaluate; a model that breaks a rule is
    /// not a failure, it yields hits.
    fn run(&self, model: &Model, conventions: &Conventions, rules: &[&RuleDef]) -> Result<Vec<Hit>, Error>;
}

/// The id of the built-in engine that evaluates `spec`.
pub fn engine_for(spec: &RuleSpec) -> &'static str {
    if spec.reads_source() { IMPORTS_ENGINE } else { PREDICATE_ENGINE }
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

    /// A registry holding the built-in engines. The import engine has no source tree here, so it
    /// reports nothing; use `with_source_root` where the files are at hand.
    pub fn with_defaults() -> Result<Self, Error> {
        Self::with_import_engine(ImportEngine::detached()?)
    }

    /// `with_defaults`, with the import engine reading the source files of `scopes` in the
    /// repository at `root`.
    pub fn with_source_root(root: PathBuf, scopes: Vec<CodeScope>) -> Result<Self, Error> {
        Self::with_import_engine(ImportEngine::at(root, scopes)?)
    }

    fn with_import_engine(imports: ImportEngine) -> Result<Self, Error> {
        let mut registry = Self::new();
        registry.register(Box::new(PredicateEngine::new()?))?;
        registry.register(Box::new(imports))?;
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
