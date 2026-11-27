//! Small filesystem helpers for files that are not part of the model.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use crate::error::Error;

/// Creates `path` with `bytes` and fails with `Error::AlreadyExists` when anything is already
/// there, atomically, so two racing initialisations cannot both win. Creates missing parent
/// directories.
pub fn write_new(path: &Path, display: &str, bytes: &[u8]) -> Result<(), Error> {
    let io = |source| Error::Io { path: path.to_path_buf(), source };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(io)?;
    }
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(path).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists { Error::AlreadyExists(display.to_string()) } else { io(e) }
    })?;
    file.write_all(bytes).map_err(io)
}
