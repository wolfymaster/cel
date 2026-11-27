//! Atomic file writes shared by every writer of model files.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::error::Error;

/// How many temporary names are tried before giving up; they only clash with leftovers of other
/// runs or a concurrent writer.
const MAX_TEMP_NAME_ATTEMPTS: u32 = 1000;

/// Creates a new sibling of `path` for staging: `.<name>.tmp<pid>-<n>`, with the first `n` that
/// is free, opened with `create_new` so an existing file (or a symlink planted there) is never
/// opened.
fn create_temp(path: &Path) -> io::Result<(PathBuf, fs::File)> {
    let dir = path.parent().ok_or_else(|| io::Error::other("path has no parent directory"))?;
    let name = path.file_name().unwrap_or(OsStr::new("file")).to_string_lossy();
    for n in 0..MAX_TEMP_NAME_ATTEMPTS {
        let temp = dir.join(format!(".{name}.tmp{}-{n}", std::process::id()));
        match fs::OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("no free temporary file name"))
}

fn remove_temps(temps: &[(PathBuf, PathBuf)]) {
    for (temp, _) in temps {
        // Best effort: the error that made us clean up is the one worth reporting, and a temp
        // file that is already gone is what we want.
        let _ = fs::remove_file(temp);
    }
}

/// Replaces or creates every file of `writes`, then removes `removals`. Every new content is
/// staged in a temporary sibling first (and synced); only when all are staged are they renamed
/// into place and the removals done. A staging failure leaves every target as it was and removes
/// the temporaries. A rename failing midway still removes the remaining temporaries but cannot
/// undo the renames before it. Missing parent directories are created.
pub fn commit_files(writes: &[(PathBuf, Vec<u8>)], removals: &[PathBuf]) -> Result<(), Error> {
    let io_error = |path: &Path| {
        let path = path.display().to_string();
        move |source| Error::Io { path, source }
    };
    for (path, _) in writes {
        let dir = path.parent().ok_or_else(|| Error::Io {
            path: path.display().to_string(),
            source: io::Error::other("path has no parent directory"),
        })?;
        fs::create_dir_all(dir).map_err(io_error(dir))?;
    }
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (path, bytes) in writes {
        let result = create_temp(path).and_then(|(temp, mut file)| {
            staged.push((temp.clone(), path.clone()));
            file.write_all(bytes).and_then(|()| file.sync_all())
        });
        if let Err(source) = result {
            remove_temps(&staged);
            return Err(Error::Io { path: path.display().to_string(), source });
        }
    }
    for (index, (temp, path)) in staged.iter().enumerate() {
        if let Err(source) = fs::rename(temp, path) {
            remove_temps(&staged[index..]);
            return Err(Error::Io { path: path.display().to_string(), source });
        }
    }
    for path in removals {
        fs::remove_file(path).map_err(io_error(path))?;
    }
    Ok(())
}

/// Writes `bytes` to `path` through a staged temporary and a rename, so a reader never sees half
/// a file and a failure leaves the old content.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    commit_files(&[(path.to_path_buf(), bytes.to_vec())], &[])
}

/// What `create_new` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateOutcome {
    Created,
    /// Something (a file, a directory or a symlink) was already at the path; it is untouched.
    AlreadyExists,
}

/// Creates `path` with `bytes` unless anything is already there, atomically, so two racing
/// creators cannot both win. Creates missing parent directories.
pub fn create_new(path: &Path, bytes: &[u8]) -> Result<CreateOutcome, Error> {
    let io = |source| Error::Io { path: path.display().to_string(), source };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(io)?;
    }
    match fs::OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => file.write_all(bytes).map(|()| CreateOutcome::Created).map_err(io),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(CreateOutcome::AlreadyExists),
        Err(e) => Err(io(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut found: Vec<String> =
            fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        found.sort();
        found
    }

    #[test]
    fn test_commit_files_writes_replaces_and_removes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("old"), "1").unwrap();
        fs::write(dir.path().join("gone"), "x").unwrap();
        let writes = vec![(dir.path().join("old"), b"2".to_vec()), (dir.path().join("sub/new"), b"3".to_vec())];
        commit_files(&writes, &[dir.path().join("gone")]).unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("old")).unwrap(), "2");
        assert_eq!(fs::read_to_string(dir.path().join("sub/new")).unwrap(), "3");
        assert_eq!(names(dir.path()), ["old", "sub"]);
        assert_eq!(names(&dir.path().join("sub")), ["new"]);
    }

    #[test]
    fn test_commit_files_changes_nothing_when_a_directory_cannot_be_made() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("file"), "x").unwrap();
        fs::write(dir.path().join("keep"), "old").unwrap();
        let writes = vec![(dir.path().join("keep"), b"new".to_vec()), (dir.path().join("file/inside"), b"y".to_vec())];
        assert!(commit_files(&writes, &[]).is_err());
        assert_eq!(fs::read_to_string(dir.path().join("keep")).unwrap(), "old");
        assert_eq!(names(dir.path()), ["file", "keep"]);
    }

    #[test]
    fn test_commit_files_removes_temporaries_when_a_rename_fails() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("blocked/child")).unwrap();
        let writes = vec![(dir.path().join("a"), b"1".to_vec()), (dir.path().join("blocked"), b"2".to_vec())];
        assert!(commit_files(&writes, &[]).is_err());
        assert_eq!(names(dir.path()), ["a", "blocked"], "no temporary files are left");
    }

    #[test]
    fn test_create_new_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("sub/t");
        assert_eq!(create_new(&target, b"one").unwrap(), CreateOutcome::Created);
        assert_eq!(create_new(&target, b"two").unwrap(), CreateOutcome::AlreadyExists);
        assert_eq!(fs::read_to_string(&target).unwrap(), "one");
    }

    #[test]
    fn test_temp_names_never_reuse_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("t");
        let pid = std::process::id();
        fs::write(dir.path().join(format!(".t.tmp{pid}-0")), "planted").unwrap();
        write_atomic(&target, b"real").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "real");
        assert_eq!(fs::read_to_string(dir.path().join(format!(".t.tmp{pid}-0"))).unwrap(), "planted");
    }
}
