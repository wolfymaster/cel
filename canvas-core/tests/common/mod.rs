//! Helpers shared by every integration test file.

use canvas_core::{Id, Kind, Model, Op, apply_op};

pub fn id(raw: &str) -> Id {
    Id::new(raw).expect("test ids are valid")
}

pub fn kind(raw: &str) -> Kind {
    Kind::new(raw).expect("test kinds are valid")
}

/// Keeps only the ops that succeed one by one, so the result is always a valid model.
pub fn evolve(base: &Model, list: &[Op]) -> Model {
    list.iter().fold(base.clone(), |model, op| apply_op(&model, op).unwrap_or(model))
}
