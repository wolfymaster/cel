//! The private SSH keys a server keeps, and trying them on a remote.
//!
//! Each key is a directory named after its fingerprint: `key`, the private key as ssh reads it, and
//! `about.json`. Only the user the server runs as may read them. Nothing here returns, prints or
//! logs a private key.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use cel_extract::{GitConfig, ProcessConfig, ProcessOutput, SshIdentity, run_process};
use serde::{Deserialize, Serialize};

use crate::error::Error;

const KEY_FILE: &str = "key";
const ABOUT_FILE: &str = "about.json";
const KNOWN_HOSTS_FILE: &str = "known_hosts";
/// A key being added or removed. What a crash leaves here is deleted by the next change.
const UNFINISHED_DIR: &str = "unfinished";

/// Far above the largest key ssh-keygen makes (a 16384 bit RSA key is about 12 KiB).
const MAX_KEY_BYTES: usize = 32 * 1024;
const MAX_NAME_CHARS: usize = 64;
/// Each key costs one connection to a remote that refuses them all.
const MAX_KEYS: usize = 20;

const KEYGEN_PROGRAM: &str = "ssh-keygen";
const KEYGEN_TIMEOUT: Duration = Duration::from_secs(10);
const PRIVATE_KEY_MARK: &str = "PRIVATE KEY-----";
const FINGERPRINT_PREFIX: &str = "SHA256:";
/// Public key types whose private half stays in a hardware token.
const HARDWARE_KEY_PREFIX: &str = "sk-";

/// What git says when ssh ended before it could talk to the remote's git, whatever the reason.
const NO_ACCESS: &str = "Could not read from remote repository";
/// What ssh says when the reason was not the key, so another key cannot help.
const NOT_THE_KEY: [&str; 7] = [
    "ssh: connect to host",
    "ssh: Could not resolve hostname",
    "Host key verification failed",
    "Connection closed by",
    "Connection reset by",
    "Connection timed out",
    "ssh: not found",
];

/// What may be shown of a stored key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredKey {
    /// What the person called it.
    pub name: String,
    /// `SHA256:...`, as `ssh-keygen -l` prints it.
    pub fingerprint: String,
    /// The line to give the host.
    pub public_key: String,
    /// Milliseconds since the Unix epoch.
    pub added_at: u64,
}

impl StoredKey {
    /// Names the key in a URL or a path.
    pub fn id(&self) -> String {
        self.fingerprint.trim_start_matches(FINGERPRINT_PREFIX).replace('/', "_").replace('+', "-")
    }
}

/// The keys in one directory. Safe to share between threads; a second process on the same directory
/// is not supported.
#[derive(Debug)]
pub struct SshKeys {
    dir: PathBuf,
    /// By remote URL, the id of the key that worked last; `None` for the ssh setup of the server's
    /// own user.
    /// shortcut: kept in memory, so the first fetch after a restart tries the keys in order again;
    /// write it down when servers hold enough keys for that to be slow.
    worked: Mutex<HashMap<String, Option<String>>>,
    changing: Mutex<()>,
}

impl PartialEq for SshKeys {
    fn eq(&self, other: &Self) -> bool {
        self.dir == other.dir
    }
}

impl Eq for SshKeys {}

impl SshKeys {
    /// The keys kept in `dir`, which is created when the first one is added.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, worked: Mutex::default(), changing: Mutex::default() }
    }

    /// The stored keys, oldest first.
    pub fn list(&self) -> Result<Vec<StoredKey>, Error> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io_error(&self.dir, e)),
        };
        let mut keys = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| io_error(&self.dir, e))?;
            if entry.file_name() == UNFINISHED_DIR || entry.file_name() == KNOWN_HOSTS_FILE {
                continue;
            }
            let about = entry.path().join(ABOUT_FILE);
            let text = match fs::read(&about) {
                Ok(text) => text,
                // Removed since the directory was read.
                Err(e) if e.kind() == ErrorKind::NotFound && !entry.path().exists() => continue,
                Err(e) => return Err(io_error(&about, e)),
            };
            keys.push(serde_json::from_slice(&text).map_err(|e| io_error(&about, e.into()))?);
        }
        keys.sort_by(|a: &StoredKey, b| (a.added_at, &a.fingerprint).cmp(&(b.added_at, &b.fingerprint)));
        Ok(keys)
    }

    /// Stores `private_key`, the text of a private key file. Fails with `SshKeyRefused`, which never
    /// quotes the key, when it is not one, has a passphrase, is stored already, or `name` is not a
    /// short line of text.
    pub fn add(&self, name: &str, private_key: &str, added_at: u64) -> Result<StoredKey, Error> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > MAX_NAME_CHARS || name.chars().any(char::is_control) {
            return Err(Error::SshKeyRefused("the name must be 1 to 64 characters on one line".to_owned()));
        }
        let private_key = normalized(private_key)?;
        let _changing = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        let stored = self.list()?;
        if stored.len() >= MAX_KEYS {
            return Err(Error::SshKeyRefused(format!("{MAX_KEYS} keys are stored already: remove one first")));
        }
        create_private_dir(&self.dir)?;
        let unfinished = Unfinished::create(self.dir.join(UNFINISHED_DIR))?;
        let key_file = unfinished.0.join(KEY_FILE);
        write_private(&key_file, private_key.as_bytes())?;
        let public_key = public_half(&key_file)?;
        let fingerprint = fingerprint_of(&public_key)?;
        if let Some(same) = stored.iter().find(|key| key.fingerprint == fingerprint) {
            return Err(Error::SshKeyRefused(format!("this key is stored already, as {}", same.name)));
        }
        let key = StoredKey { name: name.to_owned(), fingerprint, public_key, added_at };
        let about = unfinished.0.join(ABOUT_FILE);
        let text = serde_json::to_vec_pretty(&key).map_err(|e| io_error(&about, e.into()))?;
        write_private(&about, &text)?;
        let home = self.dir.join(key.id());
        fs::rename(&unfinished.0, &home).map_err(|e| io_error(&home, e))?;
        fs::File::open(&self.dir).and_then(|dir| dir.sync_all()).map_err(|e| io_error(&self.dir, e))?;
        Ok(key)
    }

    /// Deletes the key called `id`. `false` when there is none.
    pub fn remove(&self, id: &str) -> Result<bool, Error> {
        let _changing = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.list()?.iter().any(|key| key.id() == id) {
            return Ok(false);
        }
        let home = self.dir.join(id);
        // Moved away first, so that a removal cut short never leaves a key that is listed but unusable.
        let unfinished = Unfinished::create(self.dir.join(UNFINISHED_DIR))?;
        fs::rename(&home, unfinished.0.join(id)).map_err(|e| io_error(&home, e))?;
        fs::remove_dir_all(&unfinished.0).map_err(|e| io_error(&unfinished.0, e))?;
        Ok(true)
    }

    /// Runs `attempt`, which talks to the remote at `url`, with one stored key after the other until
    /// one is let in, and then with the ssh setup of the server's own user. The one that worked last
    /// for `url` goes first. All attempts share the deadline of `config`. Any failure that another key
    /// cannot mend ends it at once. For a `url` that is not ssh, runs `attempt` once with `config`.
    pub(crate) fn run<T>(
        &self,
        url: &str,
        config: &GitConfig,
        attempt: impl Fn(&GitConfig) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let keys: Vec<String> = if is_ssh(url) { self.list()?.iter().map(StoredKey::id).collect() } else { Vec::new() };
        if keys.is_empty() {
            return attempt(config);
        }
        let tried = keys.len();
        let mut candidates: Vec<Option<String>> = keys.into_iter().map(Some).chain([None]).collect();
        let last = self.worked().get(url).cloned();
        // Stable, so the others keep their order.
        candidates.sort_by_key(|candidate| Some(candidate) != last.as_ref());

        let started = Instant::now();
        let mut refusal = None;
        for candidate in candidates {
            let left = config.timeout.saturating_sub(started.elapsed());
            if left.is_zero() {
                break;
            }
            let ssh_identity = candidate.as_ref().map(|id| SshIdentity {
                private_key: self.dir.join(id).join(KEY_FILE),
                known_hosts: self.dir.join(KNOWN_HOSTS_FILE),
            });
            match attempt(&GitConfig { timeout: left, ssh_identity, ..config.clone() }) {
                Ok(done) => {
                    self.worked().insert(url.to_owned(), candidate);
                    return Ok(done);
                }
                Err(error) if key_was_refused(&error) => {
                    // The server's own setup says little about why the stored keys did not do.
                    if candidate.is_some() || refusal.is_none() {
                        refusal = Some(error);
                    }
                }
                // Its own user may not know the host, which is no news about the stored keys.
                Err(error) if candidate.is_none() => return Err(refusal.map_or(error, |r| none_accepted(r, tried))),
                Err(error) => return Err(error),
            }
        }
        Err(refusal.map_or(
            Error::GitTimeout { command: "with the stored SSH keys".to_owned(), timeout: config.timeout },
            |refusal| none_accepted(refusal, tried),
        ))
    }

    fn worked(&self) -> std::sync::MutexGuard<'_, HashMap<String, Option<String>>> {
        self.worked.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// `ssh://` or git's short form, `user@host:path`.
pub fn is_ssh(url: &str) -> bool {
    url.starts_with("ssh://")
        || (!url.contains("://")
            && url
                .split_once(':')
                .is_some_and(|(host, path)| !host.is_empty() && !host.contains('/') && !path.is_empty()))
}

/// Whether `said`, what git printed or an error that quotes it, is about a remote that could not be
/// opened over ssh. Another key may be all it needs.
pub fn is_access_failure(said: &str) -> bool {
    said.contains(NO_ACCESS)
}

fn key_was_refused(error: &Error) -> bool {
    let Error::GitFailed { stderr, .. } = error else {
        return false;
    };
    is_access_failure(stderr) && !NOT_THE_KEY.iter().any(|said| stderr.contains(said))
}

fn none_accepted(refusal: Error, tried: usize) -> Error {
    match refusal {
        Error::GitFailed { command, code, stderr } => {
            let keys = if tried == 1 {
                "the stored SSH key was not accepted".to_owned()
            } else {
                format!("none of the {tried} stored SSH keys was accepted")
            };
            Error::GitFailed { command, code, stderr: format!("{keys}: {stderr}") }
        }
        other => other,
    }
}

/// The key as ssh reads it: line feeds only, and one at the end, which pasting often loses.
fn normalized(private_key: &str) -> Result<String, Error> {
    if private_key.len() > MAX_KEY_BYTES {
        return Err(Error::SshKeyRefused("this is too large for a private key".to_owned()));
    }
    let text = private_key.trim_start_matches('\u{feff}').trim().replace("\r\n", "\n").replace('\r', "\n");
    if text.starts_with("ssh-") || text.starts_with("ecdsa-") {
        return Err(Error::SshKeyRefused(
            "this is the public half: use the private key, the file without .pub".to_owned(),
        ));
    }
    if text.starts_with("PuTTY-User-Key-File") {
        return Err(Error::SshKeyRefused(
            "this is a PuTTY key: export it in PuTTYgen as an OpenSSH key first".to_owned(),
        ));
    }
    if !text.contains(PRIVATE_KEY_MARK) {
        return Err(Error::SshKeyRefused("this is not a private key".to_owned()));
    }
    Ok(text + "\n")
}

/// The public key of the private one in `key_file`, as one line.
fn public_half(key_file: &Path) -> Result<String, Error> {
    // An empty passphrase, so a key that has one fails instead of asking.
    let args = [OsStr::new("-y"), OsStr::new("-P"), OsStr::new(""), OsStr::new("-f"), key_file.as_os_str()];
    let output = keygen(&args, None)?;
    if output.code != Some(0) {
        let said = String::from_utf8_lossy(&output.stderr);
        return Err(Error::SshKeyRefused(
            if said.contains("passphrase") {
                "this key has a passphrase, which nobody could type in when the server uses it: make a key without one"
            } else {
                "this private key could not be read: it may be cut short"
            }
            .to_owned(),
        ));
    }
    let line = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if line.starts_with(HARDWARE_KEY_PREFIX) {
        return Err(Error::SshKeyRefused("this key works only with its hardware token plugged in".to_owned()));
    }
    Ok(line)
}

fn fingerprint_of(public_key: &str) -> Result<String, Error> {
    let args = ["-l", "-E", "sha256", "-f", "-"].map(OsStr::new);
    let output = keygen(&args, Some(public_key.as_bytes()))?;
    let said = String::from_utf8_lossy(&output.stdout);
    said.split_whitespace()
        .find(|word| word.starts_with(FINGERPRINT_PREFIX))
        .map(str::to_owned)
        .ok_or_else(|| Error::SshKeyRefused("this private key could not be read".to_owned()))
}

fn keygen(args: &[&OsStr], input: Option<&[u8]>) -> Result<ProcessOutput, Error> {
    let config = ProcessConfig { timeout: KEYGEN_TIMEOUT, ..ProcessConfig::default() };
    Ok(run_process(OsStr::new(KEYGEN_PROGRAM), args, None, input, &config)?)
}

/// A directory that is deleted when it is dropped, unless it was renamed.
struct Unfinished(PathBuf);

impl Unfinished {
    fn create(path: PathBuf) -> Result<Self, Error> {
        match fs::remove_dir_all(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(io_error(&path, e)),
            _ => {}
        }
        create_private_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        // It is gone when the change went through; what stays otherwise is deleted by the next one.
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn create_private_dir(path: &Path) -> Result<(), Error> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path).map_err(|e| io_error(path, e))
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(path)
        .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()))
        .map_err(|e| io_error(path, e))
}

fn io_error(path: &Path, source: std::io::Error) -> Error {
    Error::Io { path: path.display().to_string(), source }
}
