//! `canvas describe`, `annotate`, `annotations` and `annotation`: thin clients of a running
//! canvas server's MCP tools, so the tools stay the one implementation and the open page follows
//! every change over its event stream.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use canvas_app::{AnnotationKind, AnnotationSeverity, AnnotationStatus};
use canvas_mcp::{TOOL_ANNOTATE, TOOL_LIST_ANNOTATIONS, TOOL_RESOLVE_ANNOTATION, TOOL_SET_LAYER_DESCRIPTION};
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{RoleClient, ServiceExt};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cli::{AnnotateArgs, AnnotationCommand, AnnotationsArgs, Command, DescribeArgs};
use crate::error::Error;
use crate::exit::EXIT_OK;
use crate::{print_json, print_text};

/// Where `canvas serve` listens by default, MCP endpoint included.
pub const DEFAULT_SERVER_URL: &str = "http://127.0.0.1:7878/mcp";
/// Name the client announces in `initialize`; the server records it as the author of narration
/// that names none.
const CLIENT_NAME: &str = "canvas-cli";
/// What stands in for a control character of agent text when it is shown to a person.
const REPLACEMENT: char = '\u{FFFD}';

/// Time and size limits of one command.
#[derive(Clone, Copy, Debug)]
pub struct NarrateConfig {
    /// How long the connection and handshake may take.
    pub connect_timeout: Duration,
    /// How long one tool call may take.
    pub request_timeout: Duration,
    /// Largest text accepted from a file or stdin, so a wrong file cannot fill memory.
    pub max_text_bytes: u64,
}

impl Default for NarrateConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(30),
            max_text_bytes: 1 << 20,
        }
    }
}

/// Checks that `raw` is an http or https URL; clap runs it on `--server`.
pub fn parse_server_url(raw: &str) -> Result<String, String> {
    let rest = raw.strip_prefix("http://").or_else(|| raw.strip_prefix("https://"));
    match rest {
        Some(rest) if !rest.is_empty() && !rest.starts_with('/') && !raw.contains(char::is_whitespace) => {
            Ok(raw.to_owned())
        }
        _ => Err(format!("{raw:?} is not an http:// or https:// URL")),
    }
}

/// Replaces every control character of `text` except newline, so text written by an agent cannot
/// drive the terminal it is shown on (escape sequences, cursor moves, bells). Tab becomes a space.
pub fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' => '\n',
            '\t' => ' ',
            c if c.is_control() => REPLACEMENT,
            c => c,
        })
        .collect()
}

/// Where a command's text comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextSource {
    Inline(String),
    File(PathBuf),
    Stdin,
}

/// The text of `source`, refused when blank or over `max_bytes`.
pub fn read_text(source: &TextSource, stdin: &mut dyn Read, max_bytes: u64) -> Result<String, Error> {
    let (name, mut reader): (String, Box<dyn Read + '_>) = match source {
        TextSource::Inline(text) => return non_blank(text.clone(), "--text"),
        TextSource::File(path) => {
            let file = std::fs::File::open(path).map_err(|source| Error::Io { path: path.clone(), source })?;
            (path.display().to_string(), Box::new(file))
        }
        TextSource::Stdin => ("stdin".to_owned(), Box::new(stdin)),
    };
    let mut bytes = Vec::new();
    let read = reader.by_ref().take(max_bytes + 1).read_to_end(&mut bytes);
    read.map_err(|source| Error::Io { path: PathBuf::from(&name), source })?;
    if bytes.len() as u64 > max_bytes {
        return Err(Error::Usage(format!("{name} holds more than {max_bytes} bytes of text")));
    }
    let text = String::from_utf8(bytes).map_err(|_| Error::NotUtf8(name.clone()))?;
    non_blank(text, &name)
}

fn non_blank(text: String, name: &str) -> Result<String, Error> {
    if text.trim().is_empty() {
        return Err(Error::Usage(format!("{name} is empty: there is nothing to send")));
    }
    Ok(text)
}

/// What an annotation is about, as the tools spell it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Anchor {
    Layer,
    Node { id: String },
    Edge { id: String },
}

impl std::fmt::Display for Anchor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Layer => f.write_str("layer"),
            Self::Node { id } => write!(f, "node:{id}"),
            Self::Edge { id } => write!(f, "edge:{id}"),
        }
    }
}

#[derive(Serialize)]
struct SetDescriptionCall<'a> {
    layer: &'a str,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    author: Option<&'a str>,
}

#[derive(Serialize)]
struct AnnotateCall<'a> {
    layer: &'a str,
    anchor: &'a Anchor,
    kind: String,
    severity: String,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    author: Option<&'a str>,
}

#[derive(Serialize)]
struct ListCall<'a> {
    layer: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
}

#[derive(Serialize)]
struct ResolveCall<'a> {
    layer: &'a str,
    id: &'a str,
    status: String,
}

/// A layer's description as `set_layer_description` and `list_annotations` return it.
#[derive(Debug, Serialize, Deserialize)]
pub struct DescriptionReply {
    pub text: String,
    pub author: String,
    pub updated_at: u64,
    pub stale: bool,
}

#[derive(Debug, Deserialize)]
struct SetDescriptionReply {
    description: DescriptionReply,
}

/// An annotation as `annotate`, `resolve_annotation` and `list_annotations` return it, with the
/// kind, severity and status as the server spells them; `orphaned` only comes with a listing.
#[derive(Debug, Serialize, Deserialize)]
pub struct AnnotationReply {
    pub id: String,
    pub anchor: Anchor,
    pub kind: String,
    pub severity: String,
    pub status: String,
    #[serde(default)]
    pub status_by: Option<String>,
    pub text: String,
    pub author: String,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orphaned: Option<bool>,
}

/// What `list_annotations` returns.
#[derive(Debug, Serialize, Deserialize)]
pub struct ListReply {
    pub layer: String,
    pub description: Option<DescriptionReply>,
    pub annotations: Vec<AnnotationReply>,
}

#[derive(Deserialize)]
struct Envelope {
    error: Refusal,
}

#[derive(Deserialize)]
struct Refusal {
    code: String,
    message: String,
}

/// One session with a canvas server, with a typed method per tool.
pub struct Connection {
    client: RunningService<RoleClient, ClientConfig>,
    config: NarrateConfig,
}

impl Connection {
    /// Connects to the MCP endpoint at `url`. Fails with `ServerUnreachable` when the server does
    /// not answer the handshake within `config.connect_timeout`.
    pub async fn open(url: &str, config: NarrateConfig) -> Result<Self, Error> {
        let unreachable = |reason: String| Error::ServerUnreachable { url: url.to_owned(), reason };
        let info = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new(CLIENT_NAME, env!("CARGO_PKG_VERSION")),
        );
        let transport = StreamableHttpClientTransport::from_uri(url.to_owned());
        let client = tokio::time::timeout(config.connect_timeout, info.serve(transport))
            .await
            .map_err(|_| unreachable(format!("no answer within {:?}", config.connect_timeout)))?
            .map_err(|e| unreachable(e.to_string()))?;
        Ok(Self { client, config })
    }

    /// Ends the session.
    pub async fn close(mut self) {
        // The command has its answer; a failure to say goodbye changes nothing.
        let _ = self.client.close().await;
    }

    async fn call<A: Serialize, R: DeserializeOwned>(&self, tool: &'static str, args: &A) -> Result<R, Error> {
        let Value::Object(arguments) = serde_json::to_value(args)? else {
            return Err(Error::ServerProtocol(format!("{tool}: arguments are not an object")));
        };
        let params = CallToolRequestParams::new(tool).with_arguments(arguments);
        let result = tokio::time::timeout(self.config.request_timeout, self.client.call_tool(params))
            .await
            .map_err(|_| Error::ServerProtocol(format!("{tool}: no answer within {:?}", self.config.request_timeout)))?
            .map_err(|e| Error::ServerProtocol(format!("{tool}: {e}")))?;
        let text = result
            .content
            .first()
            .and_then(|block| block.as_text())
            .map(|text| text.text.as_str())
            .ok_or_else(|| Error::ServerProtocol(format!("{tool}: the reply has no text")))?;
        if result.is_error == Some(true) {
            let Envelope { error } = serde_json::from_str(text)
                .map_err(|e| Error::ServerProtocol(format!("{tool}: unreadable refusal: {e}")))?;
            return Err(Error::Refused(format!("{}: {}", error.code, error.message)));
        }
        serde_json::from_str(text).map_err(|e| Error::ServerProtocol(format!("{tool}: unreadable reply: {e}")))
    }

    pub async fn set_layer_description(
        &self,
        layer: &str,
        text: &str,
        author: Option<&str>,
    ) -> Result<DescriptionReply, Error> {
        let reply: SetDescriptionReply =
            self.call(TOOL_SET_LAYER_DESCRIPTION, &SetDescriptionCall { layer, text, author }).await?;
        Ok(reply.description)
    }

    pub async fn annotate(
        &self,
        layer: &str,
        anchor: &Anchor,
        kind: AnnotationKind,
        severity: AnnotationSeverity,
        text: &str,
        author: Option<&str>,
    ) -> Result<AnnotationReply, Error> {
        self.call(
            TOOL_ANNOTATE,
            &AnnotateCall { layer, anchor, kind: kind.to_string(), severity: severity.to_string(), text, author },
        )
        .await
    }

    pub async fn list_annotations(&self, layer: &str, status: Option<AnnotationStatus>) -> Result<ListReply, Error> {
        self.call(TOOL_LIST_ANNOTATIONS, &ListCall { layer, status: status.map(|status| status.to_string()) }).await
    }

    pub async fn set_annotation_status(
        &self,
        layer: &str,
        id: &str,
        status: AnnotationStatus,
    ) -> Result<AnnotationReply, Error> {
        self.call(TOOL_RESOLVE_ANNOTATION, &ResolveCall { layer, id, status: status.to_string() }).await
    }
}

/// Runs a narration command against the server it names; the caller has checked that `command`
/// is one. Returns the exit code: 0 on success.
pub fn run(command: &Command, out: &mut dyn Write, stdin: &mut dyn Read) -> Result<u8, Error> {
    let config = NarrateConfig::default();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(Error::Runtime)?;
    runtime.block_on(dispatch(command, out, stdin, config))
}

async fn dispatch(
    command: &Command,
    out: &mut dyn Write,
    stdin: &mut dyn Read,
    config: NarrateConfig,
) -> Result<u8, Error> {
    match command {
        Command::Describe(args) => describe(args, out, stdin, config).await,
        Command::Annotate(args) => annotate(args, out, stdin, config).await,
        Command::Annotations(args) => annotations(args, out, config).await,
        Command::Annotation { command } => set_status(command, out, config).await,
        _ => Err(Error::InvalidConfig("not a narration command".into())),
    }
}

async fn describe(
    args: &DescribeArgs,
    out: &mut dyn Write,
    stdin: &mut dyn Read,
    config: NarrateConfig,
) -> Result<u8, Error> {
    let text = read_text(&args.text.source(), stdin, config.max_text_bytes)?;
    let connection = Connection::open(&args.server.server, config).await?;
    let outcome = connection.set_layer_description(&args.layer, &text, args.author.as_deref()).await;
    connection.close().await;
    outcome?;
    print_text(out, &format!("described {}\n", sanitize(&args.layer)))?;
    Ok(EXIT_OK)
}

async fn annotate(
    args: &AnnotateArgs,
    out: &mut dyn Write,
    stdin: &mut dyn Read,
    config: NarrateConfig,
) -> Result<u8, Error> {
    let text = read_text(&args.text.source(), stdin, config.max_text_bytes)?;
    let connection = Connection::open(&args.server.server, config).await?;
    let outcome =
        connection.annotate(&args.layer, &args.anchor(), args.kind, args.severity, &text, args.author.as_deref()).await;
    connection.close().await;
    print_text(out, &format!("{}\n", sanitize(&outcome?.id)))?;
    Ok(EXIT_OK)
}

async fn annotations(args: &AnnotationsArgs, out: &mut dyn Write, config: NarrateConfig) -> Result<u8, Error> {
    let connection = Connection::open(&args.server.server, config).await?;
    let outcome = connection.list_annotations(&args.layer, args.status.filter()).await;
    connection.close().await;
    let reply = outcome?;
    if args.json {
        print_json(out, &reply)?;
    } else {
        print_text(out, &render_listing(&reply))?;
    }
    Ok(EXIT_OK)
}

async fn set_status(command: &AnnotationCommand, out: &mut dyn Write, config: NarrateConfig) -> Result<u8, Error> {
    let (target, status) = command.target();
    let connection = Connection::open(&target.server.server, config).await?;
    let outcome = connection.set_annotation_status(&target.layer, &target.id, status).await;
    connection.close().await;
    let annotation = outcome?;
    print_text(out, &format!("{} {}\n", sanitize(&annotation.id), status_label(&annotation)))?;
    Ok(EXIT_OK)
}

/// The status as a person reads it: "resolved by ann" once someone changed it.
fn status_label(annotation: &AnnotationReply) -> String {
    match annotation.status_by.as_deref().filter(|_| annotation.status != "open") {
        Some(by) => format!("{} by {}", sanitize(&annotation.status), sanitize(by)),
        None => sanitize(&annotation.status),
    }
}

/// The human view of a listing: the description, then one line per annotation.
pub fn render_listing(reply: &ListReply) -> String {
    let mut text = String::new();
    match &reply.description {
        Some(description) => {
            let stale = if description.stale { " (stale)" } else { "" };
            text.push_str(&format!("description by {}{stale}:\n", sanitize(&description.author)));
            for line in sanitize(&description.text).lines() {
                text.push_str(&format!("  {line}\n"));
            }
        }
        None => text.push_str("no description\n"),
    }
    let rows: Vec<[String; 7]> = reply
        .annotations
        .iter()
        .map(|a| {
            [
                sanitize(&a.id),
                status_label(a),
                sanitize(&a.severity),
                sanitize(&a.kind),
                sanitize(&a.anchor.to_string()),
                if a.orphaned == Some(true) { "orphaned".to_owned() } else { String::new() },
                sanitize(a.text.lines().next().unwrap_or_default()),
            ]
        })
        .collect();
    let mut widths = [0usize; 6];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    for row in &rows {
        let cells: Vec<String> =
            row.iter().take(6).zip(widths).map(|(cell, width)| format!("{cell:<width$}")).collect();
        text.push_str(&format!("{} {}\n", cells.join(" "), row[6]));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_cases() {
        let cases = [
            ("plain", "plain"),
            ("two\nlines", "two\nlines"),
            ("\u{1b}[31mred\u{1b}[0m", "\u{FFFD}[31mred\u{FFFD}[0m"),
            ("bell\u{7}", "bell\u{FFFD}"),
            ("a\tb", "a b"),
            ("cr\r\nlf", "cr\u{FFFD}\nlf"),
            ("c1\u{9b}31m", "c1\u{FFFD}31m"),
            ("nul\0", "nul\u{FFFD}"),
            ("unicode \u{e9}\u{1f600}", "unicode \u{e9}\u{1f600}"),
        ];
        for (input, want) in cases {
            assert_eq!(sanitize(input), want, "{input:?}");
        }
    }

    #[test]
    fn test_parse_server_url_cases() {
        let cases = [
            ("http://127.0.0.1:7878/mcp", true),
            ("https://canvas.example/mcp", true),
            ("ftp://host/mcp", false),
            ("127.0.0.1:7878", false),
            ("http://", false),
            ("http:///mcp", false),
            ("http://a b/mcp", false),
            ("", false),
        ];
        for (raw, ok) in cases {
            assert_eq!(parse_server_url(raw).is_ok(), ok, "{raw:?}");
        }
    }

    #[test]
    fn test_read_text_cases() {
        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "from file\n").expect("write");
        let blank = dir.path().join("blank.txt");
        std::fs::write(&blank, " \n").expect("write");
        let binary = dir.path().join("bin");
        std::fs::write(&binary, [0xff, 0xfe]).expect("write");
        let long = "x".repeat(65);
        let cases: Vec<(TextSource, &str, Option<&str>)> = vec![
            (TextSource::Inline("hi".into()), "", Some("hi")),
            (TextSource::Inline("  ".into()), "", None),
            (TextSource::Stdin, "piped\n", Some("piped\n")),
            (TextSource::Stdin, "\n\n", None),
            (TextSource::Stdin, long.as_str(), None),
            (TextSource::File(file), "ignored", Some("from file\n")),
            (TextSource::File(blank), "", None),
            (TextSource::File(binary), "", None),
            (TextSource::File(dir.path().join("missing")), "", None),
        ];
        for (source, stdin, want) in cases {
            let got = read_text(&source, &mut stdin.as_bytes(), 64).ok();
            assert_eq!(got.as_deref(), want, "{source:?}");
        }
    }

    fn reply(orphaned: Option<bool>, stale: bool) -> ListReply {
        let annotation = |id: &str, anchor: Anchor, text: &str| AnnotationReply {
            id: id.into(),
            anchor,
            kind: "risk".into(),
            severity: "must".into(),
            status: "open".into(),
            status_by: None,
            text: text.into(),
            author: "ann".into(),
            created_at: 1,
            updated_at: 1,
            orphaned,
        };
        let mut closed = annotation("a22", Anchor::Layer, "whole");
        closed.status = "resolved".into();
        closed.status_by = Some("bob\u{1b}".into());
        ListReply {
            layer: "feat/x".into(),
            description: Some(DescriptionReply {
                text: "line one\u{1b}[2J\nline two".into(),
                author: "ann".into(),
                updated_at: 1,
                stale,
            }),
            annotations: vec![annotation("a1", Anchor::Node { id: "api".into() }, "first\u{1b}[31m\nsecond"), closed],
        }
    }

    #[test]
    fn test_render_listing_shows_description_markers_and_one_line_per_annotation() {
        let text = render_listing(&reply(Some(true), true));
        assert!(text.starts_with("description by ann (stale):\n  line one\u{FFFD}[2J\n  line two\n"), "{text}");
        assert!(text.contains("a1  open             must risk node:api orphaned first\u{FFFD}[31m\n"), "{text}");
        assert!(text.contains("a22 resolved by bob\u{FFFD} must risk layer    "), "{text}");
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(!text.contains("second"), "{text}");
        let fresh = render_listing(&reply(Some(false), false));
        assert!(!fresh.contains("stale") && !fresh.contains("orphaned"), "{fresh}");
    }
}
