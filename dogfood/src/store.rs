use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use canvas_core::{Model, deserialize, serialize};

use crate::error::Error;

const ROOT: &str = ".canvas";
const SUBDIRS: [&str; 3] = ["nodes", "edges", "machines"];

/// Reads `<dir>/.canvas/`. A missing directory is an empty model, so `apply` can seed a new repo.
pub fn load(dir: &Path) -> Result<Model, Error> {
    let mut files = BTreeMap::new();
    for sub in SUBDIRS {
        let sub_dir = dir.join(ROOT).join(sub);
        if !sub_dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&sub_dir).map_err(|e| Error::io(&sub_dir, e))? {
            let path = entry.map_err(|e| Error::io(&sub_dir, e))?.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned();
            let text = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
            files.insert(format!("{ROOT}/{sub}/{name}"), text);
        }
    }
    Ok(deserialize(&files)?)
}

/// Rewrites `<dir>/.canvas/` to hold exactly `model`: writes every element, then deletes the
/// files of elements that no longer exist.
pub fn save(dir: &Path, model: &Model) -> Result<(), Error> {
    let files = serialize(model)?;
    for (rel, text) in &files {
        let path = dir.join(rel);
        let parent = path.parent().expect("serialized paths always have a parent");
        fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        fs::write(&path, text).map_err(|e| Error::io(&path, e))?;
    }
    for sub in SUBDIRS {
        let sub_dir = dir.join(ROOT).join(sub);
        if !sub_dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&sub_dir).map_err(|e| Error::io(&sub_dir, e))? {
            let path = entry.map_err(|e| Error::io(&sub_dir, e))?.path();
            let rel = path.strip_prefix(dir).expect("entry lives under dir").to_string_lossy().replace('\\', "/");
            if !files.contains_key(&rel) {
                fs::remove_file(&path).map_err(|e| Error::io(&path, e))?;
            }
        }
    }
    Ok(())
}
