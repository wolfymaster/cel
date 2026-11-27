use std::fs;
use std::path::Path;

use canvas_core::apply_raw_ops;

use crate::error::Error;
use crate::store;

/// Applies the JSON array of ops in `ops_file` to `<dir>/.canvas/` atomically: a rejected batch
/// leaves the directory untouched. Returns the number of ops applied.
pub fn apply(dir: &Path, ops_file: &Path) -> Result<usize, Error> {
    let text = fs::read_to_string(ops_file).map_err(|e| Error::io(ops_file, e))?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|source| Error::Json { path: ops_file.to_owned(), source })?;
    let serde_json::Value::Array(ops) = value else {
        return Err(Error::OpsNotArray { path: ops_file.to_owned() });
    };
    let next = apply_raw_ops(&store::load(dir)?, &ops)?;
    store::save(dir, &next)?;
    Ok(ops.len())
}
