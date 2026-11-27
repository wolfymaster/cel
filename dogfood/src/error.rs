use std::path::PathBuf;

use thiserror::Error;

/// Every way a dogfood command can fail.
#[derive(Debug, Error)]
pub enum Error {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: std::io::Error },
    #[error("{path}: invalid JSON: {source}")]
    Json { path: PathBuf, source: serde_json::Error },
    #[error("{path}: expected a JSON array of ops")]
    OpsNotArray { path: PathBuf },
    #[error(transparent)]
    Canvas(#[from] canvas_core::Error),
    #[error(transparent)]
    Apply(#[from] canvas_core::ApplyError),
    #[error("{0}")]
    Usage(String),
}

impl Error {
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io { path: path.into(), source }
    }
}
