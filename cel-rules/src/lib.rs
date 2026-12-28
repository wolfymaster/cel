//! Evaluates the architecture rules of a cel. `cel-core` owns the rule files and the model;
//! this crate runs rules over a model through pluggable engines and reports violations, including
//! the ones a layer merge introduces that no single layer shows.

mod engine;
mod error;
mod imports;
mod merge;
mod predicate;
mod ruleset;
mod violation;

pub use cel_core::{UNKNOWN_NODE_VIOLATION, UNKNOWN_RULE_VIOLATION};
pub use engine::{EngineRegistry, Hit, RuleEngine, engine_for};
pub use error::Error;
pub use imports::{IMPORTS_ENGINE, ImportEngine, check_globs};
pub use merge::{CheckedMerge, merge_checked, merge_checked_against};
pub use predicate::{PREDICATE_ENGINE, PredicateEngine};
pub use ruleset::{RuleSet, rule_problems};
pub use violation::Violation;
