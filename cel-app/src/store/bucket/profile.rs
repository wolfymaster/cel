//! Reads one profile of the AWS shared-config files (`~/.aws/credentials` and `~/.aws/config`).
//!
//! The home directory and the file overrides come from the injected environment lookup, never from
//! the process. A key pair found in a profile is the only secret here; nothing in this module puts a
//! value in an error or a `Debug` output.

use std::collections::BTreeMap;
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::credentials::{EnvLookup, env_text};
use crate::error::Error;

const HOME: &str = "HOME";
const CREDENTIALS_FILE_OVERRIDE: &str = "AWS_SHARED_CREDENTIALS_FILE";
const CONFIG_FILE_OVERRIDE: &str = "AWS_CONFIG_FILE";
const CREDENTIALS_FILE_DEFAULT: &str = ".aws/credentials";
const CONFIG_FILE_DEFAULT: &str = ".aws/config";
const KEY_ID: &str = "aws_access_key_id";
const SECRET: &str = "aws_secret_access_key";
const TOKEN: &str = "aws_session_token";
const REGION: &str = "region";
const ENDPOINT: &str = "endpoint_url";

pub(super) struct Profile {
    pub(super) key_id: String,
    pub(super) secret: String,
    pub(super) token: Option<String>,
    pub(super) region: Option<String>,
    pub(super) endpoint: Option<String>,
}

impl fmt::Debug for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Profile(redacted)")
    }
}

pub(super) enum Lookup {
    Found(Profile),
    /// Why the profile gave nothing; safe to show.
    Absent(String),
}

/// Loads profile `name`. The credentials file wins over the config file for a key both define.
pub(super) fn load(name: &str, get: EnvLookup<'_>) -> Result<Lookup, Error> {
    let Some(credentials_path) = file_path(get, CREDENTIALS_FILE_OVERRIDE, CREDENTIALS_FILE_DEFAULT)? else {
        return Ok(Lookup::Absent("no home directory to find the AWS files in".to_owned()));
    };
    let Some(config_path) = file_path(get, CONFIG_FILE_OVERRIDE, CONFIG_FILE_DEFAULT)? else {
        return Ok(Lookup::Absent("no home directory to find the AWS files in".to_owned()));
    };
    let config_headers = if name == "default" {
        vec!["default".to_owned(), "profile default".to_owned()]
    } else {
        vec![format!("profile {name}")]
    };
    let sections =
        match (read_section(&credentials_path, &[name.to_owned()]), read_section(&config_path, &config_headers)) {
            (Ok(credentials), Ok(config)) => [credentials, config],
            (Err(reason), _) | (_, Err(reason)) => return Ok(Lookup::Absent(reason)),
        };
    if sections.iter().all(Option::is_none) {
        return Ok(Lookup::Absent(format!("profile {name} is in neither the AWS credentials nor the config file")));
    }
    let mut values = BTreeMap::new();
    for (key, value) in sections.into_iter().flatten().flatten() {
        values.entry(key).or_insert(value);
    }
    let mut take = |key: &str| values.remove(key).filter(|value| !value.is_empty());
    let (key_id, secret) = (take(KEY_ID), take(SECRET));
    let (Some(key_id), Some(secret)) = (key_id, secret) else {
        return Ok(Lookup::Absent(format!("profile {name} has no complete access key pair")));
    };
    Ok(Lookup::Found(Profile { key_id, secret, token: take(TOKEN), region: take(REGION), endpoint: take(ENDPOINT) }))
}

fn file_path(
    get: EnvLookup<'_>,
    override_var: &'static str,
    default_under_home: &str,
) -> Result<Option<PathBuf>, Error> {
    if let Some(path) = env_text(get, override_var)? {
        return Ok(Some(PathBuf::from(path)));
    }
    Ok(env_text(get, HOME)?.map(|home| PathBuf::from(home).join(default_under_home)))
}

/// The key/values of the first section whose header is one of `headers`. `None` when the file is
/// absent or has no such section; `Err` carries a safe reason when it cannot be read.
fn read_section(path: &Path, headers: &[String]) -> Result<Option<BTreeMap<String, String>>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{} cannot be read ({})", path.display(), error.kind())),
    };
    let mut found = None;
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            let header = header.split_whitespace().collect::<Vec<_>>().join(" ");
            inside = headers.contains(&header);
            if inside {
                found.get_or_insert_with(BTreeMap::new);
            }
        } else if inside && let Some((key, value)) = line.split_once('=') {
            found.get_or_insert_with(BTreeMap::new).insert(key.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    Ok(found)
}
