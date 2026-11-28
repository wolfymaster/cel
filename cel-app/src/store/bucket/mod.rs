//! The object-store backend: an S3-compatible bucket under one prefix, written with conditional puts.

mod client;
mod credentials;
mod spec;

pub use client::{
    Bucket, BucketCreate, BucketEntry, BucketListing, BucketObject, BucketReplace, ETag, Pause, ThreadPause,
};
pub use credentials::EnvLookup;
pub use spec::{CredentialSource, S3Location};
