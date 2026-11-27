//! Dogfood tooling around canvas-core: check, apply and layer for a repo's `.canvas/` model.

mod apply;
mod check;
mod error;
mod layer;
mod store;

pub use apply::apply;
pub use check::{Report, check};
pub use error::Error;
pub use layer::{Summary, layer};
