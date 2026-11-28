//! The object-store backend: an S3-compatible bucket under one prefix, written with conditional puts.

mod spec;

pub use spec::{CredentialSource, S3Location};
