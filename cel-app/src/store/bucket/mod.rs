//! The object-store backend: an S3-compatible bucket under one prefix, written with conditional puts.

mod cache;
mod client;
mod credentials;
mod gc;
mod plans;
mod profile;
mod records;
mod spec;
mod store;
mod wire;

pub use client::{
    Bucket, BucketCreate, BucketEntry, BucketListing, BucketObject, BucketReplace, ETag, Pause, ThreadPause,
};
pub use credentials::EnvLookup;
pub use spec::{CredentialSource, S3Location};
pub use store::BucketStore;
