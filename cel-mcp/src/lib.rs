//! MCP adapter over `cel-app`: maps tool calls to `App` methods and app results and errors to
//! MCP results. The tool list follows the active layer's lifecycle state, and the peer is told
//! whenever it changes.
//!
//! Tool refusals (guard failures, unknown layers, rejected ops) are tool results with `is_error`
//! whose text is `{"error": {"code", "message"}}`. Unknown tools and arguments that do not match
//! a tool's schema are protocol errors (`invalid_params`).

mod error;
mod hints;
mod render;
mod tools;
mod wire;

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use cel_app::{App, CodebaseCheckouts};
use cel_core::{Clock, Entropy};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, JsonObject, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig,
};
use rmcp::service::{Peer, RequestContext};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;

pub use tools::{
    DEFAULT_AUTHOR, TOOL_ANNOTATE, TOOL_APPLY_OPS, TOOL_CREATE_LAYER, TOOL_DESCRIBE_CODE_CHANGE, TOOL_DIAGRAM,
    TOOL_DIFF, TOOL_GENERATE_SPEC, TOOL_LIST_ANNOTATIONS, TOOL_LIST_LAYERS, TOOL_NEW_ID, TOOL_PLAN_CHAT,
    TOOL_RESOLVE_ANNOTATION, TOOL_SEARCH, TOOL_SELECT_LAYER, TOOL_SET_LAYER_DESCRIPTION,
};

pub use wire::{
    AnchorWire, AnnotateArgs, AnnotationReply, DescribeReply, DescriptionReply, KindWord, ListAnnotationsArgs,
    ListReply, ResolveAnnotationArgs, SetLayerDescriptionArgs, SeverityWord, StatusWord,
};

use tools::{Ctx, Failure, Reply, Toolbox};

/// Descriptors of every tool a session can call, whatever its active layer's state. For a server
/// that lists tools once for sessions it has not opened yet.
pub fn all_tools() -> Vec<rmcp::model::Tool> {
    let toolbox = Toolbox::<cel_app::SystemClock, cel_app::OsEntropy>::new();
    toolbox.all_names().into_iter().filter_map(|name| toolbox.descriptor(name)).collect()
}

/// The handler as the binary runs it.
pub type LiveMcp = CelMcp<cel_app::SystemClock, cel_app::OsEntropy>;

/// The MCP server for one session over a shared `App`.
///
/// Generic over the app's clock and entropy rather than fixed to `LiveApp`, so tests drive it
/// with a fake clock and counting entropy; the binary uses `LiveMcp`. Each `CelMcp` is one
/// session with its own active layer and is deliberately not `Clone`: a transport that serves
/// many sessions builds one `CelMcp::new(app.clone())` per session.
///
/// The session also watches the app's change events and sends `tools/list_changed` when another
/// session changes what the active layer offers. The watcher starts with the first request and
/// stops when the session's handler is dropped.
pub struct CelMcp<C: Clock + Clone, E: Entropy> {
    inner: Arc<Inner<C, E>>,
}

struct Inner<C: Clock + Clone, E: Entropy> {
    app: Arc<App<C, E>>,
    /// The repository the app's code lives in, when it has one.
    code: Option<CodebaseCheckouts>,
    toolbox: Toolbox<C, E>,
    /// The session's active layer name; see `Ctx`.
    active: Mutex<Option<String>>,
    /// The tool names last announced or listed to the client. Compared under its lock, so two
    /// racing refreshes cannot both report the same change.
    offered: Mutex<Vec<&'static str>>,
    watcher: OnceLock<WatcherGuard>,
}

/// Aborts the watcher task when the session's state is dropped.
struct WatcherGuard(JoinHandle<()>);

impl Drop for WatcherGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<C, E> CelMcp<C, E>
where
    C: Clock + Clone + Send + Sync + 'static,
    E: Entropy + Send + 'static,
{
    /// A session with no active layer and no git repository: `impact` refuses with `no_repository`.
    pub fn new(app: Arc<App<C, E>>) -> Self {
        Self::build(app, None)
    }

    /// Like [`CelMcp::new`], for an app whose code `code` finds, so `impact` can compare revisions.
    pub fn with_code(app: Arc<App<C, E>>, code: CodebaseCheckouts) -> Self {
        Self::build(app, Some(code))
    }

    fn build(app: Arc<App<C, E>>, code: Option<CodebaseCheckouts>) -> Self {
        let toolbox = Toolbox::new();
        let offered = Mutex::new(toolbox.fixed_names());
        let inner = Inner { app, code, toolbox, active: Mutex::new(None), offered, watcher: OnceLock::new() };
        Self { inner: Arc::new(inner) }
    }
}

impl<C, E> Inner<C, E>
where
    C: Clock + Clone + Send + Sync + 'static,
    E: Entropy + Send + 'static,
{
    fn ctx(&self) -> Ctx<'_, C, E> {
        Ctx { app: &self.app, code: self.code.as_ref(), active: &self.active, client_name: None, cancelled: &|| false }
    }

    /// Recomputes the offered tools and reports whether they differ from what the client last
    /// saw. When the listing cannot be computed the answer is "changed", so a client never keeps
    /// a stale list; the failure itself surfaces on its next `tools/list`.
    fn refresh_offered(&self) -> bool {
        let mut offered = self.offered.lock().unwrap_or_else(PoisonError::into_inner);
        match self.toolbox.visible_names(&self.ctx()) {
            Ok(now) if now == *offered => false,
            Ok(now) => {
                *offered = now;
                true
            }
            Err(error) => {
                tracing::warn!(%error, "could not compute the offered tools");
                true
            }
        }
    }

    fn run(
        &self,
        name: &str,
        args: JsonObject,
        client_name: Option<&str>,
        cancelled: &dyn Fn() -> bool,
    ) -> (Result<Reply, Failure>, bool) {
        let ctx = Ctx { client_name, cancelled, ..self.ctx() };
        let outcome = self.toolbox.dispatch(&ctx, name, args);
        (outcome, self.refresh_offered())
    }

    /// Starts the change-event watcher once per session.
    fn ensure_watcher(self: &Arc<Self>, peer: &Peer<RoleServer>) {
        self.watcher.get_or_init(|| {
            let events = self.app.subscribe();
            WatcherGuard(tokio::spawn(watch(Arc::downgrade(self), events, peer.clone())))
        });
    }
}

async fn notify(peer: &Peer<RoleServer>) {
    if let Err(error) = peer.notify_tool_list_changed().await {
        tracing::warn!(%error, "could not send tools/list_changed");
    }
}

/// Forwards `tools/list_changed` when an event on the session's active layer, from any session,
/// changes what it offers. Holds only a `Weak` so the session's drop ends it.
async fn watch<C, E>(
    session: std::sync::Weak<Inner<C, E>>,
    mut events: tokio::sync::broadcast::Receiver<cel_app::AppEvent>,
    peer: Peer<RoleServer>,
) where
    C: Clock + Clone + Send + Sync + 'static,
    E: Entropy + Send + 'static,
{
    loop {
        let relevant = match events.recv().await {
            Ok(event) => {
                session.upgrade().is_some_and(|s| event.layer.is_some() && event.layer == s.ctx().active_name())
            }
            Err(RecvError::Lagged(missed)) => {
                tracing::warn!(missed, "session lagged behind app events; refreshing the tool list");
                true
            }
            Err(RecvError::Closed) => return,
        };
        let Some(inner) = session.upgrade() else {
            return;
        };
        if !relevant {
            continue;
        }
        match tokio::task::spawn_blocking(move || inner.refresh_offered()).await {
            Ok(true) => notify(&peer).await,
            Ok(false) => {}
            Err(error) => tracing::error!(%error, "tool list refresh task failed"),
        }
    }
}

/// Sent in the `initialize` reply so every client starts with the plan-then-layer habit.
pub const INSTRUCTIONS: &str = "\
For non-trivial work, show your work live. Work is organised by release (a feature or release being \
shipped): start with create_release, then create_plan with release=... for each workstream, then add task \
nodes, edges and refs with update_plan. Related plans share a release and are ordered with update_release \
add_need; unrelated work gets its own release. A release ships only when every plan is complete and nothing \
is blocked, and a person signs it off: when get_release says ready, tell them and stop. Keep a diagram layer up to date as you work: create_layer once, and after every task \
that changes the code or design, model it with apply_ops on that layer and tie the plan node to its \
layer node with update_plan link_layer, before you plan_done the task. A task done without a layer \
link is a gap in the diagrams. Mark progress as you go with plan_start and plan_done, keep node notes \
current, and run check_rules before you finish. When a task has several steps, create a child plan \
for them with create_plan parent=... and work that plan; the task is done once its child plan is. \
The person watches the plan in a browser and cannot reach your terminal. When you need a decision or \
information from them, do not guess and do not stop: put the question on the node with the update_plan \
op block (node and question), then call plan_chat with wait_seconds in a loop until they answer, passing \
back the `confirm` of the previous call each time. Their answer moves the node back to proposed: plan_start \
it and carry on. Whenever you ask the person a question, in plan_chat or in a block, \
you are waiting for an answer: keep calling plan_chat with wait_seconds until one arrives, say you got it with \
plan_chat say, and carry on without being told to. The one other way to wait, when you can run shell commands in the \
background and are woken when they exit, is `cel plans wait <plan>` in the repository (with --server and the URL of this \
MCP endpoint when the server runs on another machine). Never end your turn on an unanswered question without one of the two. Use plan_chat to read and answer \
their messages at any time. Several conversations can run at once: work from the `context` each message comes with, \
answer it with say and reply_to its id, and leave messages about plans you are not working on to the agent that is. \
When you mention a step, plan, release or diagram element to the person, link it, as in [[step:build]] or [[node:svc-api]]. When the work forks on a choice, add a decision node with the options you see \
(update_plan add_decision, then one add_branch per option) instead of choosing silently; if the person should \
choose, block the decision with a question and wait with plan_chat, and do not decide for them; if they answer in words \
that name an option, take that option with the decide op. \
Architecture decision records (ADRs) hold the long-term decisions about how this system works. Before any \
design or architecture choice, look them up with list_adrs (pass the node you are changing) and follow them; \
link the ones a step follows with update_plan link_adr. If the work cannot follow one, do not go around it: \
ask the person whether to supersede it. When a decision is made during the work, by you or the person, that settles how the system \
works from now on (how services communicate, who owns data, which technology or process is used), ask the person \
whether to capture it, then record it with record_adr, with its reasoning, assumptions and constraints (on a branch layer, which takes no edits, with `cel adr add` in \
the checkout). Plan replies carry an `inbox` of unread messages and a `hints` list of \
suggested next steps.";

fn text_result(text: String, is_error: bool) -> CallToolResponse {
    let content = vec![ContentBlock::text(text)];
    let result = if is_error { CallToolResult::error(content) } else { CallToolResult::success(content) };
    result.into()
}

impl<C, E> ServerHandler for CelMcp<C, E>
where
    C: Clock + Clone + Send + Sync + 'static,
    E: Entropy + Send + 'static,
{
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().enable_tool_list_changed().build())
            .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        self.inner.ensure_watcher(&context.peer);
        let inner = Arc::clone(&self.inner);
        let names = tokio::task::spawn_blocking(move || {
            let mut offered = inner.offered.lock().unwrap_or_else(PoisonError::into_inner);
            let names = inner.toolbox.visible_names(&inner.ctx())?;
            offered.clone_from(&names);
            Ok::<_, cel_app::Error>(names)
        })
        .await
        .map_err(|e| McpError::internal_error(format!("tool listing task failed: {e}"), None))?
        .map_err(|e| {
            tracing::error!(error = %e, "listing tools failed");
            McpError::internal_error("listing tools failed; the server logged the details", None)
        })?;
        let tools = names
            .into_iter()
            .map(|name| {
                self.inner
                    .toolbox
                    .descriptor(name)
                    .ok_or_else(|| McpError::internal_error(format!("listed tool {name} has no descriptor"), None))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        self.inner.ensure_watcher(&context.peer);
        let inner = Arc::clone(&self.inner);
        let peer = context.peer.clone();
        let cancel = context.ct.clone();
        let name = request.name.into_owned();
        let args = request.arguments.unwrap_or_default();
        let client_name = context.peer.peer_info().map(|info| info.client_info.name.clone());
        // The mutation and its notification run in a detached task: if the client abandons the
        // request and this future is dropped, the change still commits and the peer is still told.
        let call = tokio::spawn(async move {
            let (outcome, changed) = tokio::task::spawn_blocking(move || {
                inner.run(&name, args, client_name.as_deref(), &|| cancel.is_cancelled())
            })
            .await?;
            if changed {
                notify(&peer).await;
            }
            Ok::<_, tokio::task::JoinError>(outcome)
        });
        let outcome = call
            .await
            .and_then(|joined| joined)
            .map_err(|e| McpError::internal_error(format!("tool task failed: {e}"), None))?;
        match outcome {
            Ok(Reply::Json(value)) => Ok(text_result(value.to_string(), false)),
            Ok(Reply::Text(text)) => Ok(text_result(text, false)),
            Err(Failure::Refused(error)) => Ok(text_result(error.envelope().to_string(), true)),
            Err(Failure::BadArgs(message)) => Err(McpError::invalid_params(message, None)),
            Err(Failure::UnknownTool(name)) => Err(McpError::invalid_params(format!("unknown tool {name:?}"), None)),
        }
    }
}
