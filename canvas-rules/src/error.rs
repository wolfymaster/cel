use canvas_core::{EngineId, RuleName};
use thiserror::Error;

/// Every way running rules can fail. Violations are results, not errors: this enum is for
/// misconfiguration, such as a rule that names an engine nobody registered.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum Error {
    #[error("an engine with id {0} is already registered")]
    DuplicateEngine(EngineId),
    #[error("no engine registered for id {0}")]
    UnknownEngine(EngineId),
    #[error("no rule named {0}")]
    UnknownRule(RuleName),
    /// A name this crate builds itself (an engine id, a synthetic rule name) failed validation.
    #[error("invalid built-in name: {0}")]
    InvalidBuiltinName(canvas_core::Error),
}
