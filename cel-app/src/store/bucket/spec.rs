//! The location of an object-store spec: `s3://<bucket>[/<prefix>][?<query>]`.
//!
//! Parsing is pure: the environment (`AWS_ENDPOINT_URL`, `AWS_REGION`) is read by the client, which
//! checks an endpoint found there with the same rules as one written in the spec. Errors echo
//! `s3://<bucket>/<prefix>` without the query and without userinfo, never a value they did not validate.

use std::net::{IpAddr, Ipv4Addr};
use std::str::FromStr;

use crate::error::Error;
use crate::store::BackendId;

const SCHEME: &str = "s3://";
const MIN_BUCKET_LEN: usize = 3;
const MAX_BUCKET_LEN: usize = 63;
const RESERVED_BUCKET_PREFIX: &str = "xn--";
const RESERVED_BUCKET_SUFFIX: &str = "-s3alias";
const MAX_PREFIX_BYTES: usize = 512;
const MAX_REGION_LEN: usize = 64;
const MAX_PROFILE_LEN: usize = 64;

/// Where the credentials come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialSource {
    /// The process environment, then the shared-config profile named by `AWS_PROFILE` (or `default`).
    Auto,
    /// Only the process environment: access keys, a container credentials URI or a web identity token.
    Env,
    /// Only this profile of the AWS shared-config files.
    Profile(String),
    /// The EC2 instance metadata service.
    Instance,
}

/// An `http(s)://host[:port]` service address with nothing else in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    https: bool,
    host: String,
    port: Option<u16>,
}

impl Endpoint {
    /// Fails unless `text` is `https://host[:port]`, or `http://host[:port]` with a loopback host
    /// and `allow_http`. No userinfo, path, query or fragment. `allow_http` with a host that is
    /// not loopback is refused whatever the scheme, so the flag never reads as permission for
    /// plain HTTP anywhere else.
    pub(super) fn parse(text: &str, allow_http: bool) -> Result<Self, &'static str> {
        let (https, rest) = if let Some(rest) = text.strip_prefix("https://") {
            (true, rest)
        } else if let Some(rest) = text.strip_prefix("http://") {
            (false, rest)
        } else {
            return Err("the endpoint must start with https:// or http://");
        };
        let authority = rest.strip_suffix('/').unwrap_or(rest);
        if authority.contains('@') {
            return Err("the endpoint must not contain userinfo");
        }
        if authority.contains(['/', '?', '#']) {
            return Err("the endpoint must be a bare host and port: no path, query or fragment");
        }
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !host.ends_with(':') && !port.contains(']') => {
                let port = port.parse::<u16>().ok().filter(|port| *port != 0).ok_or("the endpoint port is invalid")?;
                (host, Some(port))
            }
            _ => (authority, None),
        };
        let bracketed = host.strip_prefix('[').and_then(|inner| inner.strip_suffix(']'));
        let host_ok = bracketed.map_or_else(
            || !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-'),
            |inner| inner.parse::<std::net::Ipv6Addr>().is_ok(),
        );
        if !host_ok {
            return Err("the endpoint host is invalid");
        }
        let endpoint = Self { https, host: host.to_owned(), port };
        if !https && !(allow_http && endpoint.is_loopback()) {
            return Err("an http endpoint is only allowed for a loopback host with allow_http=true");
        }
        if allow_http && !endpoint.is_loopback() {
            return Err("allow_http=true is only valid with a loopback endpoint");
        }
        Ok(endpoint)
    }

    pub(super) fn is_loopback(&self) -> bool {
        if self.host == "localhost" || self.host == "[::1]" {
            return true;
        }
        self.host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
    }

    /// Virtual-hosted addressing puts the bucket in front of the host, which an IP address cannot take.
    pub(super) fn is_ip(&self) -> bool {
        self.host.starts_with('[') || self.host.parse::<IpAddr>().is_ok()
    }

    pub(super) fn is_https(&self) -> bool {
        self.https
    }

    /// The URL with `bucket.` in front of the host when `bucket` is given.
    pub(super) fn url(&self, bucket: Option<&str>) -> String {
        let scheme = if self.https { "https" } else { "http" };
        let host = bucket.map_or_else(|| self.host.clone(), |bucket| format!("{bucket}.{}", self.host));
        match self.port {
            Some(port) => format!("{scheme}://{host}:{port}"),
            None => format!("{scheme}://{host}"),
        }
    }
}

/// A parsed object-store location.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct S3Location {
    bucket: String,
    /// `/`-separated segments without a leading or trailing `/`; empty for the bucket root.
    prefix: String,
    endpoint: Option<Endpoint>,
    region: Option<String>,
    path_style: bool,
    allow_http: bool,
    credentials: CredentialSource,
}

impl S3Location {
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub(super) fn endpoint(&self) -> Option<&Endpoint> {
        self.endpoint.as_ref()
    }

    pub(super) fn region(&self) -> Option<&str> {
        self.region.as_deref()
    }

    pub(super) fn path_style(&self) -> bool {
        self.path_style
    }

    pub(super) fn allow_http(&self) -> bool {
        self.allow_http
    }

    pub fn credentials(&self) -> &CredentialSource {
        &self.credentials
    }

    /// `s3://bucket/prefix`: what errors and logs call the store. Holds no secret by construction.
    pub fn label(&self) -> String {
        if self.prefix.is_empty() {
            format!("{SCHEME}{}", self.bucket)
        } else {
            format!("{SCHEME}{}/{}", self.bucket, self.prefix)
        }
    }
}

impl FromStr for S3Location {
    type Err = Error;

    fn from_str(location: &str) -> Result<Self, Error> {
        let head_text = location.split_once('?').map_or(location, |(head, _)| head);
        let invalid = |reason: &'static str| Error::InvalidStoreSpec {
            input: format!("{}:{}", BackendId::OBJECT_STORE, crate::store::strip_userinfo(head_text)),
            reason,
        };
        if location.chars().any(char::is_control) {
            return Err(invalid("must not contain control characters"));
        }
        let rest = location.strip_prefix(SCHEME).ok_or_else(|| invalid("the location must start with s3://"))?;
        let (head, query) = rest.split_once('?').map_or((rest, None), |(head, query)| (head, Some(query)));
        let (bucket, prefix) = head.split_once('/').unwrap_or((head, ""));
        if bucket.contains('@') {
            return Err(invalid("the location must not contain userinfo"));
        }
        validate_bucket(bucket).map_err(invalid)?;
        let prefix = validate_prefix(prefix).map_err(invalid)?;
        let mut parsed = Self {
            bucket: bucket.to_owned(),
            prefix,
            endpoint: None,
            region: None,
            path_style: false,
            allow_http: false,
            credentials: CredentialSource::Auto,
        };
        let mut endpoint_text = None;
        let mut profile = None;
        let mut explicit_source = None;
        let mut seen = Vec::new();
        for pair in query.into_iter().flat_map(|query| query.split('&')) {
            let (key, value) = pair.split_once('=').ok_or_else(|| invalid("a query item must be key=value"))?;
            if seen.contains(&key) {
                return Err(invalid("a query key is given twice"));
            }
            seen.push(key);
            match key {
                "endpoint" => endpoint_text = Some(value),
                "region" => parsed.region = Some(validate_region(value).map_err(invalid)?),
                "path_style" => parsed.path_style = parse_bool(value).map_err(invalid)?,
                "allow_http" => parsed.allow_http = parse_bool(value).map_err(invalid)?,
                "profile" => profile = Some(validate_profile(value).map_err(invalid)?),
                "credentials" => {
                    explicit_source = Some(match value {
                        "env" => CredentialSource::Env,
                        "instance" => CredentialSource::Instance,
                        _ => return Err(invalid("credentials must be env or instance")),
                    })
                }
                _ => {
                    return Err(invalid(
                        "unknown query key: expected endpoint, region, path_style, allow_http, profile or credentials",
                    ));
                }
            }
        }
        parsed.credentials = match (profile, explicit_source) {
            (Some(_), Some(_)) => return Err(invalid("profile cannot be combined with credentials")),
            (Some(name), None) => CredentialSource::Profile(name),
            (None, Some(source)) => source,
            (None, None) => CredentialSource::Auto,
        };
        if let Some(text) = endpoint_text {
            parsed.endpoint = Some(Endpoint::parse(text, parsed.allow_http).map_err(invalid)?);
        }
        if parsed.bucket.contains('.') && !parsed.path_style {
            return Err(invalid("a bucket name with '.' needs path_style=true: its certificate would not match"));
        }
        Ok(parsed)
    }
}

fn parse_bool(value: &str) -> Result<bool, &'static str> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err("a flag must be true or false"),
    }
}

pub(super) fn validate_region(value: &str) -> Result<String, &'static str> {
    let valid = !value.is_empty()
        && value.len() <= MAX_REGION_LEN
        && value.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if valid { Ok(value.to_owned()) } else { Err("the region must be 1 to 64 of a-z, 0-9 and '-'") }
}

/// A name that can sit in `[profile <name>]` of the shared-config files.
pub(super) fn validate_profile(value: &str) -> Result<String, &'static str> {
    let valid = !value.is_empty()
        && value.len() <= MAX_PROFILE_LEN
        && value.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if valid { Ok(value.to_owned()) } else { Err("the profile must be 1 to 64 of A-Za-z0-9._-") }
}

fn validate_bucket(bucket: &str) -> Result<(), &'static str> {
    let edge_ok = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let valid = (MIN_BUCKET_LEN..=MAX_BUCKET_LEN).contains(&bucket.len())
        && bucket.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-')
        && edge_ok(bucket.chars().next())
        && edge_ok(bucket.chars().next_back())
        && !bucket.contains("..")
        && !looks_like_ip(bucket)
        && !bucket.starts_with(RESERVED_BUCKET_PREFIX)
        && !bucket.ends_with(RESERVED_BUCKET_SUFFIX);
    if valid {
        Ok(())
    } else {
        Err(
            "the bucket name breaks the S3 naming rules (3 to 63 of a-z, 0-9, '.', '-'; no IP address, xn-- or -s3alias)",
        )
    }
}

/// Four dot-separated runs of digits, which S3 reads as an address, not a name.
fn looks_like_ip(bucket: &str) -> bool {
    let parts: Vec<&str> = bucket.split('.').collect();
    parts.len() == 4 && parts.iter().all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
}

/// The prefix without a trailing `/`; each segment is a non-empty run of `A-Za-z0-9._-`, never `.` or `..`.
fn validate_prefix(prefix: &str) -> Result<String, &'static str> {
    let prefix = prefix.trim_end_matches('/');
    if prefix.len() > MAX_PREFIX_BYTES {
        return Err("the prefix is longer than 512 bytes");
    }
    if prefix.is_empty() {
        return Ok(String::new());
    }
    for segment in prefix.split('/') {
        let chars_ok = segment.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
        if segment.is_empty() || segment == "." || segment == ".." || !chars_ok {
            return Err("the prefix must be non-empty segments of A-Za-z0-9._- and no '.' or '..' segment");
        }
    }
    Ok(prefix.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(location: &str) -> String {
        match location.parse::<S3Location>() {
            Err(Error::InvalidStoreSpec { reason, .. }) => reason.to_owned(),
            other => panic!("{location:?} parsed or failed oddly: {other:?}"),
        }
    }

    #[test]
    fn test_spec_parses_each_accepted_form() {
        let table = [
            ("s3://my-bucket", "my-bucket", "", "s3://my-bucket"),
            ("s3://my-bucket/", "my-bucket", "", "s3://my-bucket"),
            ("s3://my-bucket/models/team-a/", "my-bucket", "models/team-a", "s3://my-bucket/models/team-a"),
            ("s3://a.b-c1/x.y_z?path_style=true", "a.b-c1", "x.y_z", "s3://a.b-c1/x.y_z"),
        ];
        for (input, bucket, prefix, label) in table {
            let location: S3Location = input.parse().unwrap();
            assert_eq!(
                (location.bucket(), location.prefix(), location.label().as_str()),
                (bucket, prefix, label),
                "{input}"
            );
            assert_eq!(location.credentials(), &CredentialSource::Auto);
        }
    }

    #[test]
    fn test_spec_parses_every_query_key() {
        let location: S3Location =
            "s3://bkt/p?endpoint=http://127.0.0.1:9000&allow_http=true&path_style=true&region=auto&credentials=instance"
                .parse()
                .unwrap();
        assert_eq!(location.endpoint().unwrap().url(None), "http://127.0.0.1:9000");
        assert!(location.allow_http() && location.path_style());
        assert_eq!(location.region(), Some("auto"));
        assert_eq!(location.credentials(), &CredentialSource::Instance);
        let https: S3Location = "s3://bkt?endpoint=https://s3.example.com/".parse().unwrap();
        assert_eq!(https.endpoint().unwrap().url(Some("bkt")), "https://bkt.s3.example.com");
        assert!(!https.allow_http() && !https.path_style());
        let v6: S3Location = "s3://bkt?endpoint=http://[::1]:9000&allow_http=true".parse().unwrap();
        assert!(v6.endpoint().unwrap().is_loopback() && v6.endpoint().unwrap().is_ip());
    }

    #[test]
    fn test_spec_refuses_each_malformed_location() {
        let table = [
            ("http://bkt", "must start with s3://"),
            ("gs://bkt", "must start with s3://"),
            ("", "must start with s3://"),
            ("s3://", "bucket name"),
            ("s3://ab", "bucket name"),
            ("s3://Bucket", "bucket name"),
            ("s3://-bucket", "bucket name"),
            ("s3://bucket-", "bucket name"),
            ("s3://bu..cket", "bucket name"),
            ("s3://bu_cket", "bucket name"),
            ("s3://192.168.5.4", "bucket name"),
            ("s3://1.2.3.4?path_style=true", "bucket name"),
            ("s3://xn--bucket", "bucket name"),
            ("s3://bucket-s3alias", "bucket name"),
            ("s3://my.bucket", "path_style=true"),
            ("s3://my.bucket?path_style=false", "path_style=true"),
            ("s3://key:secret@bucket", "userinfo"),
            ("s3://bucket/../x", "prefix"),
            ("s3://bucket/a/./x", "prefix"),
            ("s3://bucket/a//x", "prefix"),
            ("s3://bucket/a b", "prefix"),
            ("s3://bucket/%2e%2e", "prefix"),
            ("s3://bucket?bogus=1", "unknown query key"),
            ("s3://bucket?region=a&region=b", "twice"),
            ("s3://bucket?region", "key=value"),
            ("s3://bucket?region=US_EAST", "region"),
            ("s3://bucket?region=", "region"),
            ("s3://bucket?path_style=yes", "true or false"),
            ("s3://bucket?allow_http=1", "true or false"),
            ("s3://bucket?credentials=file", "env or instance"),
            ("s3://bucket?credentials=profile", "env or instance"),
            ("s3://bucket?profile=", "profile must be"),
            ("s3://bucket?profile=a%20b", "profile must be"),
            ("s3://bucket?profile=a]b", "profile must be"),
            ("s3://bucket?profile=a&profile=b", "twice"),
            ("s3://bucket?profile=a&credentials=env", "cannot be combined"),
            ("s3://bucket?credentials=instance&profile=a", "cannot be combined"),
            ("s3://bucket?endpoint=ftp://host", "https:// or http://"),
            ("s3://bucket?endpoint=http://example.com", "loopback"),
            ("s3://bucket?endpoint=http://example.com&allow_http=true", "loopback"),
            ("s3://bucket?endpoint=http://127.0.0.1", "loopback"),
            ("s3://bucket?endpoint=https://example.com&allow_http=true", "loopback"),
            ("s3://bucket?endpoint=http://127.0.0.1.evil.com&allow_http=true", "loopback"),
            ("s3://bucket?endpoint=http://localhost.&allow_http=true", "loopback"),
            ("s3://bucket?endpoint=http://LOCALHOST&allow_http=true", "loopback"),
            ("s3://bucket?endpoint=http://[::2]&allow_http=true", "loopback"),
            ("s3://bucket?endpoint=http://::1&allow_http=true", "host"),
            ("s3://bucket?endpoint=http://[::1]:&allow_http=true", "port"),
            ("s3://bucket?endpoint=https://h%41st", "host"),
            ("s3://bucket?endpoint=https://h\u{e9}st.com", "host"),
            ("s3://bucket?endpoint=http://0x7f000001&allow_http=true", "loopback"),
            ("s3://bucket?endpoint=http://127.1&allow_http=true", "loopback"),
            ("s3://bucket?endpoint=https://user:pw@example.com", "userinfo"),
            ("s3://bucket?endpoint=https://example.com/path", "bare host"),
            ("s3://bucket?endpoint=https://example.com?x=1", "bare host"),
            ("s3://bucket?endpoint=https://exa mple.com", "host"),
            ("s3://bucket?endpoint=https://example.com:0", "port"),
            ("s3://bucket?endpoint=https://example.com:99999", "port"),
        ];
        for (input, want) in table {
            let got = reason(input);
            assert!(got.contains(want), "{input}: {got:?} lacks {want:?}");
        }
    }

    #[test]
    fn test_spec_credential_source_per_query() {
        let table = [
            ("s3://bkt", CredentialSource::Auto),
            ("s3://bkt?credentials=env", CredentialSource::Env),
            ("s3://bkt?credentials=instance", CredentialSource::Instance),
            ("s3://bkt?profile=ci-1.x_y", CredentialSource::Profile("ci-1.x_y".into())),
        ];
        for (input, want) in table {
            assert_eq!(input.parse::<S3Location>().unwrap().credentials(), &want, "{input}");
        }
    }

    #[test]
    fn test_spec_errors_never_echo_the_query_or_userinfo() {
        let secret_queries = [
            "s3://bucket?endpoint=https://user:hunter2@example.com",
            "s3://bucket?region=hunter2_",
            "s3://bucket?profile=hunter2!",
            "s3://bucket?bogus=hunter2",
            "s3://hunter2@bucket",
            "s3://hunter2:pw@bucket/p?x=1",
        ];
        for input in secret_queries {
            let text = input.parse::<S3Location>().unwrap_err().to_string();
            assert!(!text.contains("hunter2"), "{text}");
        }
    }

    #[test]
    fn test_spec_endpoint_shapes() {
        let table = [
            ("https://s3.example.com", false, true),
            ("https://s3.example.com", true, false),
            ("https://s3.example.com:8443/", false, true),
            ("http://localhost:9000", true, true),
            ("http://localhost:9000", false, false),
            ("http://[::1]", true, true),
            ("http://[::1]:9000", true, true),
            ("http://10.0.0.1", true, false),
            ("https://", true, false),
        ];
        for (text, allow_http, ok) in table {
            assert_eq!(Endpoint::parse(text, allow_http).is_ok(), ok, "{text} allow_http={allow_http}");
        }
    }
}
