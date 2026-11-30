//! Which credentials a bucket client uses, read from an injected environment lookup.
//!
//! Nothing here reads the process environment, and nothing prints a value: `Debug` redacts. The
//! client never falls back to anonymous access or to instance metadata unless the spec asks for it.
//!
//! One order serves CI and local use: what the spec names (`profile=`, `credentials=`), else the
//! `AWS_*` variables, else the shared-config profile (`AWS_PROFILE`, or `default`).

use std::ffi::OsString;
use std::fmt;

use object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey};

use super::profile::{self, Lookup};
use super::spec::{CredentialSource, validate_profile};
use crate::error::Error;

/// Looks a variable up; `None` when it is unset.
pub type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// The text of the variable `name`: `None` when it is unset or empty. A value that is set but not
/// UTF-8 is an error, never a silent fallback to another source.
pub(super) fn env_text(get: EnvLookup<'_>, name: &'static str) -> Result<Option<String>, Error> {
    match get(name).map(OsString::into_string) {
        None => Ok(None),
        Some(Ok(text)) => Ok(Some(text).filter(|text| !text.is_empty())),
        Some(Err(_)) => Err(Error::EnvNotUnicode { name }),
    }
}

const ACCESS_KEY_ID: &str = "AWS_ACCESS_KEY_ID";
const SECRET_ACCESS_KEY: &str = "AWS_SECRET_ACCESS_KEY";
const SESSION_TOKEN: &str = "AWS_SESSION_TOKEN";
const CONTAINER_RELATIVE_URI: &str = "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI";
const CONTAINER_FULL_URI: &str = "AWS_CONTAINER_CREDENTIALS_FULL_URI";
const CONTAINER_TOKEN_FILE: &str = "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE";
const WEB_IDENTITY_TOKEN_FILE: &str = "AWS_WEB_IDENTITY_TOKEN_FILE";
const ROLE_ARN: &str = "AWS_ROLE_ARN";
const PROFILE: &str = "AWS_PROFILE";
const DEFAULT_PROFILE: &str = "default";
const TRIED_ENV: &str = "the AWS_* environment variables";

pub(super) enum Credentials {
    Static { key_id: String, secret: String, token: Option<String> },
    ContainerRelative { uri: String },
    ContainerFull { uri: String, token_file: String },
    WebIdentity { token_file: String, role_arn: String },
    Instance,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Static { .. } => "Credentials::Static(redacted)",
            Self::ContainerRelative { .. } => "Credentials::ContainerRelative(redacted)",
            Self::ContainerFull { .. } => "Credentials::ContainerFull(redacted)",
            Self::WebIdentity { .. } => "Credentials::WebIdentity(redacted)",
            Self::Instance => "Credentials::Instance",
        })
    }
}

/// A resolved source, with the region and endpoint it carries when it is a profile.
#[derive(Debug)]
pub(super) struct Resolved {
    pub(super) credentials: Credentials,
    pub(super) region: Option<String>,
    pub(super) endpoint: Option<String>,
}

impl Resolved {
    fn bare(credentials: Credentials) -> Self {
        Self { credentials, region: None, endpoint: None }
    }
}

impl Credentials {
    /// Picks the source for `source`: `Instance` and `Profile(name)` are taken as named; `Env` reads
    /// only the variables; `Auto` tries the variables, then the profile. A variable that is unset or
    /// empty counts as unset; one that is not UTF-8 fails with `EnvNotUnicode`. Fails with
    /// `MissingCredentials` naming what was tried, and never a value.
    pub(super) fn resolve(source: &CredentialSource, store: &str, get: EnvLookup<'_>) -> Result<Resolved, Error> {
        let missing = |tried: String| Error::MissingCredentials { store: store.to_owned(), tried };
        match source {
            CredentialSource::Instance => Ok(Resolved::bare(Self::Instance)),
            CredentialSource::Env => {
                Self::from_env(get, store)?.map(Resolved::bare).ok_or_else(|| missing(TRIED_ENV.to_owned()))
            }
            CredentialSource::Profile(name) => {
                from_profile(name, get)?.map_err(|reason| missing(format!("profile {name} ({reason})")))
            }
            CredentialSource::Auto => {
                if let Some(credentials) = Self::from_env(get, store)? {
                    return Ok(Resolved::bare(credentials));
                }
                let name = match env_text(get, PROFILE)? {
                    Some(name) => validate_profile(&name)
                        .map_err(|reason| missing(format!("{TRIED_ENV}; {PROFILE} is unusable: {reason}")))?,
                    None => DEFAULT_PROFILE.to_owned(),
                };
                from_profile(&name, get)?.map_err(|reason| missing(format!("{TRIED_ENV}; profile {name} ({reason})")))
            }
        }
    }

    /// The first complete environment source: access keys, a container credentials URI, then a web
    /// identity token. Only one of the key pair, or a session token without the pair, is an error:
    /// a half-set pair is a mistake to report, not a reason to try the next source.
    fn from_env(get: EnvLookup<'_>, store: &str) -> Result<Option<Self>, Error> {
        let var = |name: &'static str| env_text(get, name);
        let partial = || Error::MissingCredentials {
            store: store.to_owned(),
            tried: format!("{TRIED_ENV}, of which the access key pair is only partly set"),
        };
        let token = var(SESSION_TOKEN)?;
        match (var(ACCESS_KEY_ID)?, var(SECRET_ACCESS_KEY)?) {
            (Some(key_id), Some(secret)) => return Ok(Some(Self::Static { key_id, secret, token })),
            (None, None) if token.is_none() => {}
            _ => return Err(partial()),
        }
        if let Some(uri) = var(CONTAINER_RELATIVE_URI)? {
            return Ok(Some(Self::ContainerRelative { uri }));
        }
        if let (Some(uri), Some(token_file)) = (var(CONTAINER_FULL_URI)?, var(CONTAINER_TOKEN_FILE)?) {
            return Ok(Some(Self::ContainerFull { uri, token_file }));
        }
        if let (Some(token_file), Some(role_arn)) = (var(WEB_IDENTITY_TOKEN_FILE)?, var(ROLE_ARN)?) {
            return Ok(Some(Self::WebIdentity { token_file, role_arn }));
        }
        Ok(None)
    }

    pub(super) fn apply(self, builder: AmazonS3Builder) -> AmazonS3Builder {
        match self {
            Self::Static { key_id, secret, token } => {
                let builder = builder.with_access_key_id(key_id).with_secret_access_key(secret);
                match token {
                    Some(token) => builder.with_token(token),
                    None => builder,
                }
            }
            Self::ContainerRelative { uri } => {
                builder.with_config(AmazonS3ConfigKey::ContainerCredentialsRelativeUri, uri)
            }
            Self::ContainerFull { uri, token_file } => builder
                .with_config(AmazonS3ConfigKey::ContainerCredentialsFullUri, uri)
                .with_config(AmazonS3ConfigKey::ContainerAuthorizationTokenFile, token_file),
            Self::WebIdentity { token_file, role_arn } => builder
                .with_config(AmazonS3ConfigKey::WebIdentityTokenFile, token_file)
                .with_config(AmazonS3ConfigKey::RoleArn, role_arn),
            Self::Instance => builder,
        }
    }
}

/// The profile as a resolved source, or the reason it gave nothing.
fn from_profile(name: &str, get: EnvLookup<'_>) -> Result<Result<Resolved, String>, Error> {
    Ok(match profile::load(name, get)? {
        Lookup::Found(profile) => Ok(Resolved {
            credentials: Credentials::Static { key_id: profile.key_id, secret: profile.secret, token: profile.token },
            region: profile.region,
            endpoint: profile.endpoint,
        }),
        Lookup::Absent(reason) => Err(reason),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    type Case = (&'static [(&'static str, &'static str)], Option<&'static str>);

    fn lookup(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |name| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| OsString::from(value))
    }

    #[test]
    fn test_credentials_pick_the_first_complete_source() {
        let table: [Case; 12] = [
            (&[("AWS_ACCESS_KEY_ID", "k"), ("AWS_SECRET_ACCESS_KEY", "s")], Some("Static")),
            (&[("AWS_ACCESS_KEY_ID", "k"), ("AWS_SECRET_ACCESS_KEY", "s"), ("AWS_SESSION_TOKEN", "t")], Some("Static")),
            (&[("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI", "/creds")], Some("ContainerRelative")),
            (
                &[
                    ("AWS_CONTAINER_CREDENTIALS_FULL_URI", "http://x/y"),
                    ("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE", "/f"),
                ],
                Some("ContainerFull"),
            ),
            (&[("AWS_WEB_IDENTITY_TOKEN_FILE", "/t"), ("AWS_ROLE_ARN", "arn:x")], Some("WebIdentity")),
            (&[], None),
            (&[("AWS_ACCESS_KEY_ID", "k")], None),
            (&[("AWS_SECRET_ACCESS_KEY", "s")], None),
            (&[("AWS_ACCESS_KEY_ID", ""), ("AWS_SECRET_ACCESS_KEY", "")], None),
            (&[("AWS_WEB_IDENTITY_TOKEN_FILE", "/t")], None),
            (&[("AWS_SESSION_TOKEN", "t")], None),
            (&[("AWS_SESSION_TOKEN", "t"), ("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI", "/creds")], None),
        ];
        for (env, want) in table {
            let got = Credentials::resolve(&CredentialSource::Env, "s3://b", &lookup(env));
            match want {
                Some(name) => assert!(format!("{:?}", got.unwrap().credentials).contains(name), "{env:?}"),
                None => assert!(matches!(got, Err(Error::MissingCredentials { .. })), "{env:?}"),
            }
        }
    }

    #[test]
    fn test_credentials_a_variable_that_is_not_utf8_is_an_error_naming_it() {
        use std::os::unix::ffi::OsStringExt;
        let table: [(&str, &[&str]); 6] = [
            (ACCESS_KEY_ID, &[SECRET_ACCESS_KEY]),
            (SECRET_ACCESS_KEY, &[ACCESS_KEY_ID]),
            (SESSION_TOKEN, &[]),
            (CONTAINER_RELATIVE_URI, &[]),
            (CONTAINER_FULL_URI, &[CONTAINER_TOKEN_FILE]),
            (ROLE_ARN, &[WEB_IDENTITY_TOKEN_FILE]),
        ];
        for (name, others) in table {
            let env = move |asked: &str| {
                if asked == name {
                    Some(OsString::from_vec(vec![0xff, 0xfe]))
                } else {
                    others.contains(&asked).then(|| OsString::from("v"))
                }
            };
            let got = Credentials::resolve(&CredentialSource::Env, "s3://b", &env);
            assert!(matches!(&got, Err(Error::EnvNotUnicode { name: got }) if *got == name), "{name}: {got:?}");
        }
    }

    #[test]
    fn test_credentials_instance_ignores_the_environment() {
        let env = lookup(&[("AWS_ACCESS_KEY_ID", "k"), ("AWS_SECRET_ACCESS_KEY", "s")]);
        let got = Credentials::resolve(&CredentialSource::Instance, "s3://b", &env).unwrap();
        assert!(matches!(got.credentials, Credentials::Instance));
    }

    #[test]
    fn test_credentials_debug_redacts_every_secret() {
        let creds =
            Credentials::Static { key_id: "AKIDSECRET".into(), secret: "SHHH".into(), token: Some("TOK".into()) };
        let text = format!("{creds:?}");
        assert!(!text.contains("AKIDSECRET") && !text.contains("SHHH") && !text.contains("TOK"), "{text}");
    }

    use std::path::Path;

    use tempfile::TempDir;

    const CREDENTIALS_FILE: &str = "\
# a comment
[default]
aws_access_key_id = DEFKEY
aws_secret_access_key = DEFSECRET

[ci]
aws_access_key_id=CIKEY
aws_secret_access_key=CISECRET
aws_session_token = CITOKEN

[half]
aws_access_key_id = HALFKEY
";

    const CONFIG_FILE: &str = "\
[default]
region = eu-west-1

[profile ci]
region = us-west-2
endpoint_url = https://s3.example.com
aws_access_key_id = IGNORED

[profile only-config]
aws_access_key_id = CFGKEY
aws_secret_access_key = CFGSECRET
";

    const FILE_SECRETS: [&str; 6] = ["DEFSECRET", "CISECRET", "CITOKEN", "HALFKEY", "CFGSECRET", "ENVSECRET"];
    const ENV_KEYS: &[(&str, &str)] = &[("AWS_ACCESS_KEY_ID", "ENVKEY"), ("AWS_SECRET_ACCESS_KEY", "ENVSECRET")];

    fn home_with_files() -> TempDir {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".aws")).unwrap();
        std::fs::write(home.path().join(".aws/credentials"), CREDENTIALS_FILE).unwrap();
        std::fs::write(home.path().join(".aws/config"), CONFIG_FILE).unwrap();
        home
    }

    fn env_of(home: &Path, extra: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let mut pairs: Vec<(String, String)> = vec![("HOME".to_owned(), home.display().to_string())];
        pairs.extend(extra.iter().map(|(key, value)| ((*key).to_owned(), (*value).to_owned())));
        move |name| pairs.iter().find(|(key, _)| key == name).map(|(_, value)| OsString::from(value))
    }

    #[test]
    fn test_credentials_resolution_order_over_a_profile_home() {
        let auto = CredentialSource::Auto;
        let profile = |name: &str| CredentialSource::Profile(name.to_owned());
        type EnvPairs<'a> = Vec<(&'a str, &'a str)>;
        type Expected<'a> = Result<&'a str, &'a str>;
        type Case<'a> = (&'a str, CredentialSource, EnvPairs<'a>, Expected<'a>);
        let table: Vec<Case> = vec![
            ("auto: env keys beat the default profile", auto.clone(), ENV_KEYS.to_vec(), Ok("Static")),
            ("auto: default profile when env is empty", auto.clone(), vec![], Ok("Static")),
            ("auto: AWS_PROFILE picks the profile", auto.clone(), vec![("AWS_PROFILE", "ci")], Ok("Static")),
            ("auto: profile only in the config file", auto.clone(), vec![("AWS_PROFILE", "only-config")], Ok("Static")),
            ("auto: unknown AWS_PROFILE", auto.clone(), vec![("AWS_PROFILE", "nope")], Err("profile nope")),
            ("auto: invalid AWS_PROFILE", auto.clone(), vec![("AWS_PROFILE", "a b")], Err("AWS_PROFILE is unusable")),
            (
                "auto: half key pair profile",
                auto.clone(),
                vec![("AWS_PROFILE", "half")],
                Err("no complete access key pair"),
            ),
            (
                "auto: half env pair does not fall through",
                auto,
                vec![("AWS_ACCESS_KEY_ID", "ENVKEY")],
                Err("only partly set"),
            ),
            ("profile= pins the profile over env keys", profile("ci"), ENV_KEYS.to_vec(), Ok("Static")),
            ("profile= unknown is an error naming it", profile("missing"), vec![], Err("profile missing")),
            (
                "env only ignores profiles",
                CredentialSource::Env,
                vec![("AWS_PROFILE", "ci")],
                Err("AWS_* environment variables"),
            ),
            ("instance ignores everything", CredentialSource::Instance, vec![], Ok("Instance")),
        ];
        let home = home_with_files();
        for (name, source, extra, want) in table {
            let got = Credentials::resolve(&source, "s3://b", &env_of(home.path(), &extra));
            match (got, want) {
                (Ok(resolved), Ok(kind)) => assert!(format!("{:?}", resolved.credentials).contains(kind), "{name}"),
                (Err(error), Err(text)) => {
                    let shown = error.to_string();
                    assert!(shown.contains(text), "{name}: {shown}");
                    for secret in FILE_SECRETS {
                        assert!(!shown.contains(secret), "{name}: leaked {secret}: {shown}");
                    }
                }
                (got, want) => panic!("{name}: got {got:?}, wanted {want:?}"),
            }
        }
    }

    #[test]
    fn test_credentials_profile_carries_keys_region_and_endpoint() {
        let home = home_with_files();
        let env = env_of(home.path(), &[("AWS_PROFILE", "ci")]);
        let resolved = Credentials::resolve(&CredentialSource::Auto, "s3://b", &env).unwrap();
        match resolved.credentials {
            Credentials::Static { key_id, secret, token } => {
                assert_eq!(
                    (key_id.as_str(), secret.as_str(), token.as_deref()),
                    ("CIKEY", "CISECRET", Some("CITOKEN"))
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(resolved.region.as_deref(), Some("us-west-2"));
        assert_eq!(resolved.endpoint.as_deref(), Some("https://s3.example.com"));
        let default = Credentials::resolve(&CredentialSource::Auto, "s3://b", &env_of(home.path(), &[])).unwrap();
        assert_eq!(default.region.as_deref(), Some("eu-west-1"));
        assert_eq!(default.endpoint, None);
    }

    #[test]
    fn test_credentials_profile_file_overrides_and_missing_home() {
        let home = home_with_files();
        let elsewhere = tempfile::tempdir().unwrap();
        let alt = elsewhere.path().join("creds");
        std::fs::write(&alt, "[alt]\naws_access_key_id=A\naws_secret_access_key=B\n").unwrap();
        let alt_text = alt.display().to_string();
        let env = env_of(home.path(), &[("AWS_SHARED_CREDENTIALS_FILE", &alt_text)]);
        let got = Credentials::resolve(&CredentialSource::Profile("alt".into()), "s3://b", &env);
        assert!(got.is_ok(), "{got:?}");
        let nohome = |_: &str| None;
        let error = Credentials::resolve(&CredentialSource::Auto, "s3://b", &nohome).unwrap_err();
        assert!(error.to_string().contains("no home directory"), "{error}");
        let empty = tempfile::tempdir().unwrap();
        let error = Credentials::resolve(&CredentialSource::Auto, "s3://b", &env_of(empty.path(), &[])).unwrap_err();
        assert!(error.to_string().contains("profile default"), "{error}");
    }

    #[test]
    fn test_credentials_unreadable_profile_file_is_reported() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".aws/credentials")).unwrap();
        let error = Credentials::resolve(&CredentialSource::Auto, "s3://b", &env_of(home.path(), &[])).unwrap_err();
        assert!(error.to_string().contains("cannot be read"), "{error}");
    }
}
