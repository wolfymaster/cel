//! `cel describe`, `annotate`, `annotations` and `annotation`: thin clients of a running
//! cel server's MCP tools, so the tools stay the one implementation and the open page follows
//! every change over its event stream.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use cel_app::{ChatInbox, ChatScope};
use cel_mcp::{
    AnnotateArgs, AnnotationReply, DescribeReply, DescriptionReply, ListAnnotationsArgs, ListReply,
    ResolveAnnotationArgs, SetLayerDescriptionArgs, StatusWord, TOOL_ANNOTATE, TOOL_LIST_ANNOTATIONS, TOOL_PLAN_CHAT,
    TOOL_RESOLVE_ANNOTATION, TOOL_SET_LAYER_DESCRIPTION,
};
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{RoleClient, ServiceExt};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cli::{AnnotateArgs as AnnotateOptions, AnnotationsArgs, DescribeArgs, NarrationCommand};
use crate::error::Error;
use crate::exit::EXIT_OK;
use crate::{print_json, print_text};

/// Where `cel serve` listens by default.
pub const DEFAULT_SERVER_ORIGIN: &str = "http://127.0.0.1:7878";
/// The MCP endpoint of a server that hosts one project, at the default address: what a project
/// that is not registered talks to.
pub const DEFAULT_SERVER_URL: &str = "http://127.0.0.1:7878/mcp";
/// Name the client announces in `initialize`; the server records it as the author of narration
/// that names none.
pub(crate) const CLIENT_NAME: &str = "cel-cli";
/// How much longer than `request_timeout` the HTTP client waits on a silent socket. A call is
/// bounded by `request_timeout` first, so that it can name the tool that timed out; the client's own
/// deadline is the backstop for the transport's background tasks.
const TRANSPORT_BACKSTOP: Duration = Duration::from_secs(5);
/// What stands in for a control character of agent text when it is shown to a person.
const REPLACEMENT: char = '\u{FFFD}';

/// Time and size limits of one command.
#[derive(Clone, Copy, Debug)]
pub struct NarrateConfig {
    /// How long the connection and handshake may take.
    pub connect_timeout: Duration,
    /// How long one tool call may take.
    pub request_timeout: Duration,
    /// How long ending the session may take.
    pub close_timeout: Duration,
    /// Largest text accepted from a file or stdin, so a wrong file cannot fill memory.
    pub max_text_bytes: u64,
}

impl Default for NarrateConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(30),
            close_timeout: Duration::from_secs(2),
            max_text_bytes: 1 << 20,
        }
    }
}

/// Checks that `raw` is an http or https URL with a host; clap runs it on `--server`.
pub fn parse_server_url(raw: &str) -> Result<String, String> {
    let invalid = || format!("{raw:?} is not an http:// or https:// URL");
    let url = reqwest::Url::parse(raw).map_err(|_| invalid())?;
    // The URL parser forgives `http:///host`; a person who typed it made a mistake.
    let forgiven = raw.split_once("://").is_some_and(|(_, rest)| rest.starts_with('/'));
    match url.scheme() {
        "http" | "https" if url.host_str().is_some() && !forgiven => Ok(raw.to_owned()),
        _ => Err(invalid()),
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

/// The text of `source`, refused when blank or over `max_bytes`, or when it is standard input and
/// `stdin_is_terminal`: a person at the prompt would wait on a command that looks hung.
pub fn read_text(
    source: &TextSource,
    stdin: &mut dyn Read,
    stdin_is_terminal: bool,
    max_bytes: u64,
) -> Result<String, Error> {
    if *source == TextSource::Stdin && stdin_is_terminal {
        return Err(Error::Usage("pass --text, --file, or pipe the text".into()));
    }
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

#[derive(Deserialize)]
struct Envelope {
    error: Refusal,
}

#[derive(Deserialize)]
struct Refusal {
    code: String,
    message: String,
}

/// One session with a cel server, with a typed method per tool.
pub struct Connection {
    client: RunningService<RoleClient, ClientConfig>,
    config: NarrateConfig,
}

impl Connection {
    /// Connects to the MCP endpoint at `url`. Fails with `ServerUnreachable` when the server does
    /// not answer the handshake within `config.connect_timeout`. The HTTP client carries its own
    /// connect and read deadlines too, so a stalled socket cannot outlive the command.
    pub async fn open(url: &str, config: NarrateConfig) -> Result<Self, Error> {
        let unreachable = |reason: String| Error::ServerUnreachable { url: url.to_owned(), reason };
        let http = reqwest::Client::builder()
            .connect_timeout(config.connect_timeout)
            .read_timeout(config.request_timeout + TRANSPORT_BACKSTOP)
            .build()
            .map_err(|e| unreachable(e.to_string()))?;
        let transport =
            StreamableHttpClientTransport::with_client(http, StreamableHttpClientTransportConfig::with_uri(url));
        let info = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new(CLIENT_NAME, env!("CARGO_PKG_VERSION")),
        );
        let client = tokio::time::timeout(config.connect_timeout, info.serve(transport))
            .await
            .map_err(|_| unreachable(format!("no answer within {:?}", config.connect_timeout)))?
            .map_err(|e| unreachable(e.to_string()))?;
        Ok(Self { client, config })
    }

    /// Ends the session, waiting at most `config.close_timeout` for the server to hear it.
    pub async fn close(mut self) {
        // The command has its answer; a goodbye that fails or never arrives changes nothing.
        let _ = tokio::time::timeout(self.config.close_timeout, self.client.close()).await;
    }

    async fn call<A: Serialize, R: DeserializeOwned>(&self, tool: &'static str, args: &A) -> Result<R, Error> {
        let Value::Object(arguments) = serde_json::to_value(args)? else {
            return Err(Error::ServerProtocol(format!("{tool}: arguments are not an object")));
        };
        let params = CallToolRequestParams::new(tool).with_arguments(arguments);
        let result = tokio::time::timeout(self.config.request_timeout, self.client.call_tool(params))
            .await
            .map_err(|_| Error::ServerTimeout { tool })?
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
            return Err(Error::ServerRefused { code: error.code, message: error.message });
        }
        serde_json::from_str(text).map_err(|e| Error::ServerProtocol(format!("{tool}: unreadable reply: {e}")))
    }

    pub async fn set_layer_description(&self, args: &SetLayerDescriptionArgs) -> Result<DescriptionReply, Error> {
        let reply: DescribeReply = self.call(TOOL_SET_LAYER_DESCRIPTION, args).await?;
        reply
            .description
            .ok_or_else(|| Error::ServerProtocol(format!("{TOOL_SET_LAYER_DESCRIPTION}: the reply has no description")))
    }

    pub async fn annotate(&self, args: &AnnotateArgs) -> Result<AnnotationReply, Error> {
        self.call(TOOL_ANNOTATE, args).await
    }

    pub async fn list_annotations(&self, args: &ListAnnotationsArgs) -> Result<ListReply, Error> {
        self.call(TOOL_LIST_ANNOTATIONS, args).await
    }

    pub async fn set_annotation_status(&self, args: &ResolveAnnotationArgs) -> Result<AnnotationReply, Error> {
        self.call(TOOL_RESOLVE_ANNOTATION, args).await
    }
}

/// How long one `plan_chat` call waits. Kept under `NarrateConfig::request_timeout`, so a quiet
/// wait is not taken for a server that stopped answering.
const REPLY_WAIT_SECONDS: u32 = 20;

/// Waits on a server until the person writes in a chat of `scope`, or every plan in it is
/// complete. Confirms nothing. Fails like any call: `ServerUnreachable`, `ServerRefused`, ...
pub fn wait_for_reply(url: &str, scope: &ChatScope) -> Result<ChatInbox, Error> {
    let mut args = serde_json::json!({ "wait_seconds": REPLY_WAIT_SECONDS });
    match scope {
        ChatScope::All => {}
        ChatScope::Plan(name) => args["name"] = name.as_str().into(),
        ChatScope::Release(name) => args["release"] = name.as_str().into(),
    }
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(Error::Runtime)?;
    runtime.block_on(async {
        let connection = Connection::open(url, NarrateConfig::default()).await?;
        let outcome = loop {
            match connection.call::<_, ChatInbox>(TOOL_PLAN_CHAT, &args).await {
                Ok(inbox) if inbox.messages.is_empty() && !inbox.complete => {}
                outcome => break outcome,
            }
        };
        connection.close().await;
        outcome
    })
}

/// Runs a narration command against the server it names. Returns the exit code: 0 on success.
pub fn run(
    command: NarrationCommand<'_>,
    out: &mut dyn Write,
    stdin: &mut dyn Read,
    stdin_is_terminal: bool,
    default_server: &str,
) -> Result<u8, Error> {
    let config = NarrateConfig::default();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(Error::Runtime)?;
    let text = TextInput { stdin, is_terminal: stdin_is_terminal, max_bytes: config.max_text_bytes };
    runtime.block_on(async {
        match command {
            NarrationCommand::Describe(args) => describe(args, out, text, config, default_server).await,
            NarrationCommand::Annotate(args) => annotate(args, out, text, config, default_server).await,
            NarrationCommand::Annotations(args) => annotations(args, out, config, default_server).await,
            NarrationCommand::Annotation(command) => set_status(command, out, config, default_server).await,
        }
    })
}

/// Where a command may read its text from, and how much of it.
struct TextInput<'a> {
    stdin: &'a mut dyn Read,
    is_terminal: bool,
    max_bytes: u64,
}

impl TextInput<'_> {
    fn read(self, source: &TextSource) -> Result<String, Error> {
        read_text(source, self.stdin, self.is_terminal, self.max_bytes)
    }
}

async fn describe(
    args: &DescribeArgs,
    out: &mut dyn Write,
    text: TextInput<'_>,
    config: NarrateConfig,
    default_server: &str,
) -> Result<u8, Error> {
    let text = text.read(&args.text.source())?;
    let call = SetLayerDescriptionArgs { layer: Some(args.layer.clone()), text, author: args.author.clone() };
    let connection = Connection::open(args.server.server.as_deref().unwrap_or(default_server), config).await?;
    let outcome = connection.set_layer_description(&call).await;
    connection.close().await;
    outcome?;
    print_text(out, &format!("described {}\n", sanitize(&args.layer)))?;
    Ok(EXIT_OK)
}

async fn annotate(
    args: &AnnotateOptions,
    out: &mut dyn Write,
    text: TextInput<'_>,
    config: NarrateConfig,
    default_server: &str,
) -> Result<u8, Error> {
    let text = text.read(&args.text.source())?;
    let call = AnnotateArgs {
        layer: Some(args.layer.clone()),
        anchor: args.anchor(),
        kind: args.kind.into(),
        severity: args.severity.into(),
        text,
        author: args.author.clone(),
    };
    let connection = Connection::open(args.server.server.as_deref().unwrap_or(default_server), config).await?;
    let outcome = connection.annotate(&call).await;
    connection.close().await;
    print_text(out, &format!("{}\n", sanitize(outcome?.id.as_str())))?;
    Ok(EXIT_OK)
}

async fn annotations(
    args: &AnnotationsArgs,
    out: &mut dyn Write,
    config: NarrateConfig,
    default_server: &str,
) -> Result<u8, Error> {
    let call = ListAnnotationsArgs { layer: Some(args.layer.clone()), status: args.status.filter().map(Into::into) };
    let connection = Connection::open(args.server.server.as_deref().unwrap_or(default_server), config).await?;
    let outcome = connection.list_annotations(&call).await;
    connection.close().await;
    let reply = outcome?;
    if args.json {
        print_json(out, &reply)?;
    } else {
        print_text(out, &render_listing(&reply))?;
    }
    Ok(EXIT_OK)
}

async fn set_status(
    command: &crate::cli::AnnotationCommand,
    out: &mut dyn Write,
    config: NarrateConfig,
    default_server: &str,
) -> Result<u8, Error> {
    let (target, status) = command.target();
    let call = ResolveAnnotationArgs {
        layer: Some(target.layer.clone()),
        id: target.id.clone(),
        status: status.into(),
        author: target.author.clone(),
    };
    let connection = Connection::open(target.server.server.as_deref().unwrap_or(default_server), config).await?;
    let outcome = connection.set_annotation_status(&call).await;
    connection.close().await;
    let annotation = outcome?;
    print_text(out, &format!("{} {}\n", sanitize(annotation.id.as_str()), status_label(&annotation)))?;
    Ok(EXIT_OK)
}

/// The status as a person reads it: "resolved by ann" once someone changed it.
fn status_label(annotation: &AnnotationReply) -> String {
    match annotation.status_by.as_deref().filter(|_| annotation.status != StatusWord::Open) {
        Some(by) => format!("{} by {}", annotation.status, sanitize(by)),
        None => annotation.status.to_string(),
    }
}

/// Columns of a listing row that are padded to the widest cell; the annotation's text is the last
/// column and runs on.
const ALIGNED_COLUMNS: usize = 6;

struct ListingRow {
    aligned: [String; ALIGNED_COLUMNS],
    text: String,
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
    let rows: Vec<ListingRow> = reply
        .annotations
        .iter()
        .map(|a| ListingRow {
            aligned: [
                sanitize(a.id.as_str()),
                status_label(a),
                a.severity.to_string(),
                a.kind.to_string(),
                sanitize(&a.anchor.to_string()),
                if a.orphaned == Some(true) { "orphaned".to_owned() } else { String::new() },
            ],
            text: sanitize(a.text.lines().next().unwrap_or_default()),
        })
        .collect();
    let mut widths = [0usize; ALIGNED_COLUMNS];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(&row.aligned) {
            *width = (*width).max(cell.chars().count());
        }
    }
    for row in &rows {
        let cells: Vec<String> =
            row.aligned.iter().zip(widths).map(|(cell, width)| format!("{cell:<width$}")).collect();
        text.push_str(&format!("{} {}\n", cells.join(" "), row.text));
    }
    text
}

#[cfg(test)]
mod tests {
    use cel_core::Id;
    use cel_mcp::{AnchorWire, KindWord, SeverityWord};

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
            ("https://cel.example/mcp", true),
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
            let got = read_text(&source, &mut stdin.as_bytes(), false, 64).ok();
            assert_eq!(got.as_deref(), want, "{source:?}");
        }
    }

    #[test]
    fn test_read_text_refuses_a_terminal_for_stdin_only() {
        let refused = read_text(&TextSource::Stdin, &mut "typed".as_bytes(), true, 64);
        assert!(matches!(&refused, Err(Error::Usage(message)) if message == "pass --text, --file, or pipe the text"));
        assert_eq!(refused.expect_err("usage").exit_code(), 2);
        let inline = read_text(&TextSource::Inline("hi".into()), &mut "".as_bytes(), true, 64);
        assert_eq!(inline.ok().as_deref(), Some("hi"), "a terminal does not matter when the text is given");
    }

    #[test]
    fn test_error_server_refused_prints_sanitized_and_exits_one() {
        let error = Error::ServerRefused { code: "unknown_layer".into(), message: "no \u{1b}[31mlayer".into() };
        assert_eq!(error.to_string(), "cel server refused it: unknown_layer: no \u{FFFD}[31mlayer");
        assert_eq!(error.exit_code(), 1);
    }

    #[test]
    fn test_error_server_timeout_says_the_change_may_have_landed() {
        let error = Error::ServerTimeout { tool: TOOL_ANNOTATE };
        let message = error.to_string();
        assert!(message.contains("annotate") && message.contains("may already be applied"), "{message}");
        assert!(message.contains("cel annotations"), "{message}");
        assert_eq!(error.exit_code(), 2);
    }

    fn reply(orphaned: Option<bool>, stale: bool) -> ListReply {
        let annotation = |id: &str, anchor: AnchorWire, text: &str| AnnotationReply {
            id: Id::new(id).expect("id"),
            anchor,
            kind: KindWord::Risk,
            severity: SeverityWord::Must,
            status: StatusWord::Open,
            status_by: None,
            text: text.into(),
            author: "ann".into(),
            created_at: 1,
            updated_at: 1,
            orphaned,
        };
        let mut closed = annotation("a22", AnchorWire::Layer, "whole");
        closed.status = StatusWord::Resolved;
        closed.status_by = Some("bob\u{1b}".into());
        ListReply {
            layer: "feat/x".into(),
            description: Some(DescriptionReply {
                text: "line one\u{1b}[2J\nline two".into(),
                author: "ann".into(),
                updated_at: 1,
                stale,
            }),
            annotations: vec![
                annotation("a1", AnchorWire::Node { id: "api".into() }, "first\u{1b}[31m\nsecond"),
                closed,
            ],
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

    /// A server that completes the MCP handshake and then never answers a tool call, so the call
    /// deadline is the only thing that ends the command.
    async fn serve_handshake_then_stall() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}/mcp", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut head = vec![0u8; 16 * 1024];
                let read = socket.read(&mut head).await.expect("read request");
                let request = String::from_utf8_lossy(&head[..read]).into_owned();
                let body: Value = request
                    .split_once("\r\n\r\n")
                    .and_then(|(_, body)| serde_json::from_str(body).ok())
                    .unwrap_or(Value::Null);
                let answer = match body["method"].as_str() {
                    Some("initialize") => {
                        let result = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {
                                "protocolVersion": body["params"]["protocolVersion"],
                                "capabilities": {},
                                "serverInfo": {"name": "stall", "version": "0"},
                            },
                        })
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nmcp-session-id: s\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{result}",
                            result.len()
                        )
                    }
                    Some("tools/call") => {
                        held.push(socket);
                        continue;
                    }
                    Some(_) => "HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned(),
                    None => {
                        "HTTP/1.1 405 Method Not Allowed\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned()
                    }
                };
                socket.write_all(answer.as_bytes()).await.expect("answer");
            }
        });
        url
    }

    #[tokio::test]
    async fn test_connection_call_that_is_never_answered_times_out_naming_the_tool() {
        let url = serve_handshake_then_stall().await;
        let config = NarrateConfig { request_timeout: Duration::from_millis(300), ..NarrateConfig::default() };
        let connection = Connection::open(&url, config).await.expect("handshake");
        let call = ListAnnotationsArgs { layer: Some("l".into()), status: None };
        let outcome = connection.list_annotations(&call).await;
        connection.close().await;
        assert!(matches!(outcome, Err(Error::ServerTimeout { tool }) if tool == TOOL_LIST_ANNOTATIONS), "{outcome:?}");
    }

    #[tokio::test]
    async fn test_connection_open_to_a_server_that_never_answers_is_unreachable() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}/mcp", listener.local_addr().expect("addr"));
        let config = NarrateConfig { connect_timeout: Duration::from_millis(200), ..NarrateConfig::default() };
        let outcome = Connection::open(&url, config).await;
        assert!(matches!(outcome, Err(Error::ServerUnreachable { .. })), "{:?}", outcome.err());
        drop(listener);
    }
}
