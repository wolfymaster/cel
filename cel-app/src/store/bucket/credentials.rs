//! Which credentials a bucket client uses, read from an injected environment lookup.
//!
//! Nothing here reads the process environment, and nothing prints a value: `Debug` redacts. The
//! client never falls back to anonymous access or to instance metadata unless the spec asks for it.

use std::ffi::OsString;
use std::fmt;

use object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey};

use super::spec::CredentialSource;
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

impl Credentials {
    /// The first source that is fully set: access keys, a container credentials URI, then a web
    /// identity token; `Instance` only when the spec says so. A variable that is unset or empty
    /// counts as unset; one that is not UTF-8 fails with `EnvNotUnicode`. Fails with
    /// `MissingCredentials` when nothing is complete, or when one of the key pair, or a session
    /// token without the pair, is set.
    pub(super) fn resolve(source: CredentialSource, store: &str, get: EnvLookup<'_>) -> Result<Self, Error> {
        if source == CredentialSource::Instance {
            return Ok(Self::Instance);
        }
        let var = |name: &'static str| env_text(get, name);
        let missing = || Error::MissingCredentials { store: store.to_owned() };
        let token = var(SESSION_TOKEN)?;
        match (var(ACCESS_KEY_ID)?, var(SECRET_ACCESS_KEY)?) {
            (Some(key_id), Some(secret)) => return Ok(Self::Static { key_id, secret, token }),
            (None, None) if token.is_none() => {}
            _ => return Err(missing()),
        }
        if let Some(uri) = var(CONTAINER_RELATIVE_URI)? {
            return Ok(Self::ContainerRelative { uri });
        }
        if let (Some(uri), Some(token_file)) = (var(CONTAINER_FULL_URI)?, var(CONTAINER_TOKEN_FILE)?) {
            return Ok(Self::ContainerFull { uri, token_file });
        }
        if let (Some(token_file), Some(role_arn)) = (var(WEB_IDENTITY_TOKEN_FILE)?, var(ROLE_ARN)?) {
            return Ok(Self::WebIdentity { token_file, role_arn });
        }
        Err(missing())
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
            let got = Credentials::resolve(CredentialSource::Env, "s3://b", &lookup(env));
            match want {
                Some(name) => assert!(format!("{:?}", got.unwrap()).contains(name), "{env:?}"),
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
            let got = Credentials::resolve(CredentialSource::Env, "s3://b", &env);
            assert!(matches!(&got, Err(Error::EnvNotUnicode { name: got }) if *got == name), "{name}: {got:?}");
        }
    }

    #[test]
    fn test_credentials_instance_ignores_the_environment() {
        let env = lookup(&[("AWS_ACCESS_KEY_ID", "k"), ("AWS_SECRET_ACCESS_KEY", "s")]);
        let got = Credentials::resolve(CredentialSource::Instance, "s3://b", &env).unwrap();
        assert!(matches!(got, Credentials::Instance));
    }

    #[test]
    fn test_credentials_debug_redacts_every_secret() {
        let creds =
            Credentials::Static { key_id: "AKIDSECRET".into(), secret: "SHHH".into(), token: Some("TOK".into()) };
        let text = format!("{creds:?}");
        assert!(!text.contains("AKIDSECRET") && !text.contains("SHHH") && !text.contains("TOK"), "{text}");
    }
}
