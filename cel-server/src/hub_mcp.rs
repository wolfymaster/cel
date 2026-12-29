//! The MCP endpoint of the server itself, at `/mcp`: tools to register, list and remove the projects
//! it hosts, to add codebases to one and keep it in sync, and `use_project` to work in one of them
//! from the same session. A project's own tools also stay at `/p/<name>/mcp`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use cel_app::{BranchConflicts, BranchName, CodebaseState, ConflictTarget, ContentId, StoreStanding, SyncState};
use cel_core::Codebase;
use cel_mcp::LiveMcp;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, JsonObject, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig as McpServerInfo, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::base::Base;
use crate::conflicts_page::MAX_SHOWN_CONFLICTS;
use crate::error::Error as ServerError;
use crate::hub::{Hub, ProjectStatus, SessionRefusal};
use crate::register::{Refusal, RegisterRequest, Registrar};
use crate::server::{KeepParam, ServerState};

pub(crate) const HUB_MCP_PATH: &str = crate::runtime::MCP_PATH;

const TOOL_REGISTER: &str = "register_project";
const TOOL_UNREGISTER: &str = "unregister_project";
const TOOL_LIST: &str = "list_projects";
const TOOL_USE: &str = "use_project";
const TOOL_ADD_CODEBASE: &str = "add_codebase";
const TOOL_SYNC: &str = "sync_project";
const TOOL_LIST_CONFLICTS: &str = "list_conflicts";
const TOOL_SETTLE_CONFLICT: &str = "settle_conflict";
const PROJECT_ARG: &str = "project";
const HUB_TOOLS: [&str; 8] = [
    TOOL_REGISTER,
    TOOL_UNREGISTER,
    TOOL_LIST,
    TOOL_USE,
    TOOL_ADD_CODEBASE,
    TOOL_SYNC,
    TOOL_LIST_CONFLICTS,
    TOOL_SETTLE_CONFLICT,
];

const INSTRUCTIONS: &str = "This server hosts several cel projects, and this one endpoint is enough to work in \
any of them. Every project tool (layers, plans, narration, diagrams) is listed here and takes an optional `project` \
argument naming the project to act on. Start with list_projects. If the project you are in is listed, pass its name \
as `project` on each call, or call use_project once to make it this session's default. If it is not listed, \
register it with register_project first. register_project takes a name, the repo to clone, and where the model is \
kept (store). A project whose model is committed in its repo needs only name and repo. A project that keeps its \
model in a bucket sends store `object-store:s3://...`. A project that does not commit its model sends no repo and \
store `local-dir`: the server keeps the model. Registering again with the same arguments changes nothing.";

pub(crate) type HubMcpService = StreamableHttpService<HubMcp, LocalSessionManager>;

/// One MCP session over the hub.
pub(crate) struct HubMcp {
    hub: Arc<Hub>,
    registrar: Arc<Registrar>,
    /// The project a project tool acts on when the call names none, once `use_project` was called.
    default_project: Mutex<Option<String>>,
    /// One handler per project this session has used, so each keeps its own active layer. Tagged
    /// with the project's generation: a project that was unregistered and registered again starts
    /// a new one.
    handlers: Mutex<HashMap<String, (u64, Arc<LiveMcp>)>>,
}

/// The service mounted at `HUB_MCP_PATH`. Its sessions end when `shutdown` is cancelled.
pub(crate) fn hub_mcp_service(
    hub: Arc<Hub>,
    registrar: Arc<Registrar>,
    hosts: Vec<String>,
    shutdown: &CancellationToken,
) -> HubMcpService {
    let http =
        StreamableHttpServerConfig::default().with_allowed_hosts(hosts).with_cancellation_token(shutdown.child_token());
    let session = move || {
        Ok(HubMcp {
            hub: hub.clone(),
            registrar: registrar.clone(),
            default_project: Mutex::new(None),
            handlers: Mutex::new(HashMap::new()),
        })
    };
    StreamableHttpService::new(session, Arc::new(LocalSessionManager::default()), http)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NameArgs {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectArgs {
    #[serde(default)]
    project: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddCodebaseArgs {
    #[serde(default)]
    project: Option<String>,
    codebase: Codebase,
    #[serde(default)]
    current: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettleConflictArgs {
    #[serde(default)]
    project: Option<String>,
    branch: String,
    target: String,
    keep: KeepParam,
    #[serde(default)]
    seen: Option<String>,
}

fn codebase_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string", "description": "Lowercase letters, digits and '-'; how references name it."},
            "repo": {"type": "string", "description": "Git remote to clone it from."},
            "default_branch": {"type": "string", "description": "Omit for the repository's own default."},
            "folder": {"type": "string", "description": "The folder that holds it, when it is not the whole repository."},
            "description": {"type": "string"}
        },
        "required": ["name", "repo"],
        "additionalProperties": false
    })
}

fn project_schema() -> Value {
    json!({"type": "string", "description": "The project to act on; defaults to the one set by use_project."})
}

fn object(value: Value) -> Arc<JsonObject> {
    match value {
        Value::Object(map) => Arc::new(map),
        // Every schema below is an object literal.
        _ => Arc::new(JsonObject::new()),
    }
}

fn tools() -> Vec<Tool> {
    vec![
        Tool::new(
            TOOL_REGISTER,
            "Add a project to this server. The server clones `repo` (https://, ssh:// or git@host:path) and serves \
             it at /p/<name>/. `store` says where the model is kept: in-repo (default with a repo), hidden-refs, \
             sidecar:<git url>, object-store:s3://<bucket>[/<prefix>], or local-dir (default without a repo; the \
             server keeps the model and you fill it over the project's MCP endpoint). For a project made of \
             several repositories give `codebases` instead of `repo`, with the local-dir store: the server starts \
             a model that lists them, and clones each.",
            object(json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Letters, digits, '.', '_' and '-'; the project's URL segment."},
                    "repo": {"type": "string", "description": "Git remote to clone the code from."},
                    "store": {"type": "string", "description": "Store spec, as above."},
                    "codebases": {
                        "type": "array",
                        "items": codebase_schema()
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            })),
        ),
        Tool::new(
            TOOL_UNREGISTER,
            "Stop serving a project. Its clone and model stay on the server, so registering the name again resumes them.",
            object(json!({
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"],
                "additionalProperties": false
            })),
        ),
        Tool::new(
            TOOL_USE,
            "Make a project this session's default: project tools that name no `project` act on it. Call it \
             again to switch.",
            object(json!({
                "type": "object",
                "properties": {"name": {"type": "string", "description": "A project from list_projects."}},
                "required": ["name"],
                "additionalProperties": false
            })),
        ),
        Tool::new(
            TOOL_LIST,
            "List the projects this server hosts, whether each started, where its pages and MCP endpoint are, and, for \
             a project that lists codebases, the branch and commit each is read at, how that stands to the commit the diagram was last \
             saved from (diagram), or why it cannot be read. `sync` says how the model stands to its store's remote \
             (in-sync, ahead, behind, diverged, ...), whether conflicts wait to be settled, and the last problem.",
            object(json!({"type": "object", "properties": {}, "additionalProperties": false})),
        ),
        Tool::new(
            TOOL_ADD_CODEBASE,
            "Add a repository to a project, for everybody at once. Agree it with the person first: it cannot be \
             taken off again here. When the project had one codebase or listed none, references in the diagram, \
             layers and plans that name no codebase then name the first one. Returns `{project, added}`; `added` is \
             false when it was listed already. The server then clones it: see list_projects. A model kept in the \
             project's repository lists its codebases in `.cel/cel.json` in a commit instead.",
            object(json!({
                "type": "object",
                "properties": {
                    "project": project_schema(),
                    "codebase": codebase_schema(),
                    "current": {"type": "string", "description": "What to call the project's own repository when it lists no codebases yet; defaults to the project's name."}
                },
                "required": ["codebase"],
                "additionalProperties": false
            })),
        ),
        Tool::new(
            TOOL_SYNC,
            "Fetch the project's repositories and bring its model level with its store's remote now, instead of \
             when that is next due. Sends changes only when the server syncs by itself (--sync). Returns before it \
             is done: read the outcome from list_projects a few seconds later.",
            object(json!({
                "type": "object",
                "properties": {"project": project_schema()},
                "additionalProperties": false
            })),
        ),
        Tool::new(
            TOOL_LIST_CONFLICTS,
            "What the project's model and its store's remote changed differently: `{total, conflicts: [{branch, \
             target, ours, theirs, our_version, their_version, seen}]}`. `ours` and `theirs` say what each side did \
             (added, modified, removed). A branch is not sent while it has conflicts; ours is in use meanwhile.",
            object(json!({
                "type": "object",
                "properties": {"project": project_schema()},
                "additionalProperties": false
            })),
        ),
        Tool::new(
            TOOL_SETTLE_CONFLICT,
            "Settle one conflict from list_conflicts by keeping one side; the other side's change is dropped. Show \
             the person both versions and let them choose. Returns the conflicts that are left.",
            object(json!({
                "type": "object",
                "properties": {
                    "project": project_schema(),
                    "branch": {"type": "string"},
                    "target": {"type": "string"},
                    "keep": {"type": "string", "enum": ["ours", "theirs"]},
                    "seen": {"type": "string", "description": "`seen` of the conflict; refused when the remote changed since. Omit it when the conflict has none."}
                },
                "required": ["branch", "target", "keep"],
                "additionalProperties": false
            })),
        ),
    ]
}

/// Every project tool with an optional `project` argument added, built once. Listed whatever the
/// session has selected, because a client may read the list only when it connects.
fn project_tools() -> &'static [Tool] {
    static LISTED: OnceLock<Vec<Tool>> = OnceLock::new();
    LISTED.get_or_init(|| {
        cel_mcp::all_tools()
            .into_iter()
            .map(|mut tool| {
                let mut schema = (*tool.input_schema).clone();
                let properties = schema.entry("properties").or_insert_with(|| json!({}));
                if let Some(properties) = properties.as_object_mut() {
                    properties.insert(PROJECT_ARG.to_owned(), project_schema());
                }
                tool.input_schema = Arc::new(schema);
                tool
            })
            .collect()
    })
}

fn text_result(value: &Value, is_error: bool) -> CallToolResponse {
    let content = vec![ContentBlock::text(value.to_string())];
    let result = if is_error { CallToolResult::error(content) } else { CallToolResult::success(content) };
    result.into()
}

fn refused(refusal: &Refusal) -> CallToolResponse {
    text_result(&json!({"error": {"code": refusal.code, "message": refusal.message}}), true)
}

fn parse<T: serde::de::DeserializeOwned>(args: Option<JsonObject>) -> Result<T, McpError> {
    serde_json::from_value(Value::Object(args.unwrap_or_default()))
        .map_err(|e| McpError::invalid_params(e.to_string(), None))
}

fn session_refusal(name: &str, refusal: SessionRefusal) -> Refusal {
    match refusal {
        SessionRefusal::Unknown => Refusal {
            code: "unknown_project",
            message: format!("no project named {name}: see list_projects, or register_project"),
        },
        SessionRefusal::Failed(error) => {
            Refusal { code: "project_unavailable", message: format!("project {name} could not start: {error}") }
        }
    }
}

fn status_json(status: &ProjectStatus) -> Value {
    let base = Base::project(&status.name);
    let mut project = json!({
        "name": status.name,
        "state": if status.error.is_some() { "failed" } else { "running" },
        "error": status.error,
        "pages": format!("{}/", base.as_str()),
        "mcp": format!("{}/mcp", base.as_str()),
    });
    if let Some(sync) = sync_json(&status.standing) {
        project["sync"] = sync;
    }
    if !status.codebases.is_empty() {
        project["codebases"] = status.codebases.iter().map(|(name, state)| codebase_json(name, state)).collect();
    }
    project
}

fn codebase_json(name: &str, state: &CodebaseState) -> Value {
    let (word, branch, commit, diagram) = match state {
        CodebaseState::Pending => ("pending", None, None, None),
        CodebaseState::Ready { branch, commit, diagram, .. } => ("ready", Some(branch), Some(commit), diagram.as_ref()),
        CodebaseState::Unavailable { .. } => ("unavailable", None, None, None),
    };
    json!({
        "name": name, "state": word, "branch": branch, "commit": commit, "diagram": diagram,
        "problem": state.problem(),
    })
}

/// `None` for a store that has nothing to be in sync with.
fn sync_json(standing: &StoreStanding) -> Option<Value> {
    let state = standing.sync.map(|state| match state {
        SyncState::InSync => "in-sync",
        SyncState::Ahead => "ahead",
        SyncState::Behind => "behind",
        SyncState::Diverged => "diverged",
        SyncState::LocalOnly => "local-only",
        SyncState::RemoteOnly => "remote-only",
        SyncState::NotStored => "not-stored",
    });
    (state.is_some() || standing.problem.is_some())
        .then(|| json!({"state": state, "conflicts": standing.conflicts, "problem": standing.problem}))
}

fn conflicts_json(open: &[BranchConflicts]) -> Value {
    let total: usize = open.iter().map(|branch| branch.conflicts.len()).sum();
    let conflicts: Vec<Value> = open
        .iter()
        .flat_map(|branch| branch.conflicts.iter().map(move |conflict| (branch, conflict)))
        .take(MAX_SHOWN_CONFLICTS)
        .map(|(branch, open)| {
            json!({
                "branch": branch.branch.to_string(),
                "target": open.conflict.target.to_string(),
                "ours": open.conflict.ours.to_string(),
                "theirs": open.conflict.theirs.to_string(),
                "our_version": open.ours,
                "their_version": open.theirs,
                "seen": branch.remote.as_ref().map(ToString::to_string),
            })
        })
        .collect();
    json!({"total": total, "conflicts": conflicts})
}

/// What a failed operation tells the caller. The detail of one that is the server's fault is logged.
fn operation_refusal(error: &ServerError) -> Refusal {
    let (status, code) = error.status_and_code();
    if status.is_server_error() {
        tracing::error!(%error, "a project operation failed");
    }
    Refusal { code, message: error.for_viewers() }
}

fn invalid_value(error: cel_app::Error) -> Refusal {
    Refusal { code: "invalid_value", message: error.to_string() }
}

fn no_remote() -> Refusal {
    Refusal { code: "no_remote", message: "this project's model has no remote, so nothing can conflict".to_owned() }
}

fn replied(outcome: Result<Value, Refusal>) -> CallToolResponse {
    match outcome {
        Ok(value) => text_result(&value, false),
        Err(refusal) => refused(&refusal),
    }
}

impl ServerHandler for HubMcp {
    fn get_info(&self) -> McpServerInfo {
        McpServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(format!("{INSTRUCTIONS} {}", cel_mcp::INSTRUCTIONS))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let mut listed = tools();
        listed.extend(project_tools().iter().cloned());
        Ok(ListToolsResult::with_all_items(listed))
    }

    async fn call_tool(
        &self,
        mut request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if HUB_TOOLS.contains(&request.name.as_ref()) {
            return self.call_hub_tool(request).await;
        }
        if !project_tools().iter().any(|tool| tool.name == request.name) {
            return Err(McpError::invalid_params(format!("unknown tool {:?}", request.name), None));
        }
        let named = match request.arguments.as_mut().and_then(|args| args.remove(PROJECT_ARG)) {
            Some(Value::String(name)) => Some(name),
            Some(_) => return Err(McpError::invalid_params("`project` must be a string".to_owned(), None)),
            None => None,
        };
        let project = match self.handler_for(named) {
            Ok(project) => project,
            Err(refusal) => return Ok(refused(&refusal)),
        };
        project.call_tool(request, context).await
    }
}

impl HubMcp {
    /// `named`, else this session's default project.
    fn project_name(&self, named: Option<String>) -> Result<String, Refusal> {
        let default = || self.default_project.lock().unwrap_or_else(PoisonError::into_inner).clone();
        named.or_else(default).ok_or_else(|| Refusal {
            code: "project_required",
            message: "name the project: pass `project`, or call use_project to set a default (see list_projects)"
                .to_owned(),
        })
    }

    fn project(&self, named: Option<String>) -> Result<(String, ServerState), Refusal> {
        let name = self.project_name(named)?;
        let state = self.hub.project_state(&name).map_err(|refusal| session_refusal(&name, refusal))?;
        Ok((name, state))
    }

    async fn add_codebase(&self, args: AddCodebaseArgs) -> Result<Value, Refusal> {
        let AddCodebaseArgs { project, codebase, current } = args;
        let (name, state) = self.project(project)?;
        let app = Arc::clone(state.app());
        let added = tokio::task::spawn_blocking(move || app.add_codebase(&codebase, current.as_deref()))
            .await
            .map_err(ServerError::RenderTask)
            .and_then(|added| added.map_err(ServerError::from))
            .map_err(|error| operation_refusal(&error))?;
        if added {
            state.look_now();
        }
        Ok(json!({"project": name, "added": added}))
    }

    fn sync_project(&self, args: ProjectArgs) -> Result<Value, Refusal> {
        let (name, state) = self.project(args.project)?;
        state.look_now();
        Ok(json!({"project": name, "note": "started; see list_projects in a few seconds"}))
    }

    async fn list_conflicts(&self, args: ProjectArgs) -> Result<Value, Refusal> {
        let (_, state) = self.project(args.project)?;
        let open = state.open_conflicts().await.map_err(|error| operation_refusal(&error))?;
        Ok(conflicts_json(&open.ok_or_else(no_remote)?))
    }

    async fn settle_conflict(&self, args: SettleConflictArgs) -> Result<Value, Refusal> {
        let SettleConflictArgs { project, branch, target, keep, seen } = args;
        let (_, state) = self.project(project)?;
        let branch = BranchName::new(&branch).map_err(invalid_value)?;
        let target: ConflictTarget = target.parse().map_err(invalid_value)?;
        let seen = seen.map(|seen| seen.parse::<ContentId>()).transpose().map_err(invalid_value)?;
        let settled = state
            .settle_conflict(branch, target, keep.into(), seen)
            .await
            .map_err(|error| operation_refusal(&error))?;
        if !settled {
            return Err(no_remote());
        }
        let open = state.open_conflicts().await.map_err(|error| operation_refusal(&error))?;
        Ok(conflicts_json(&open.ok_or_else(no_remote)?))
    }

    /// The handler for `named`, else this session's default project. A handler made for an earlier
    /// start of the project is replaced, so the session never drives an app that was shut down.
    fn handler_for(&self, named: Option<String>) -> Result<Arc<LiveMcp>, Refusal> {
        let name = self.project_name(named)?;
        let generation = self.hub.project_generation(&name).map_err(|refusal| session_refusal(&name, refusal))?;
        let mut handlers = self.handlers.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, handler)) = handlers.get(&name).filter(|(cached, _)| *cached == generation) {
            return Ok(Arc::clone(handler));
        }
        let (generation, handler) =
            self.hub.project_session(&name).map_err(|refusal| session_refusal(&name, refusal))?;
        let handler = Arc::new(handler);
        handlers.insert(name, (generation, Arc::clone(&handler)));
        Ok(handler)
    }

    async fn call_hub_tool(&self, request: CallToolRequestParams) -> Result<CallToolResponse, McpError> {
        match request.name.as_ref() {
            TOOL_REGISTER => {
                let register: RegisterRequest = parse(request.arguments)?;
                Ok(match self.registrar.register(register).await {
                    Ok(entry) => {
                        let base = Base::project(&entry.name);
                        text_result(
                            &json!({
                                "name": entry.name,
                                "repo": entry.repo,
                                "store": entry.store,
                                "pages": format!("{}/", base.as_str()),
                                "mcp": format!("{}/mcp", base.as_str()),
                                "note": "registered; the server starts the project within a few seconds, see list_projects",
                            }),
                            false,
                        )
                    }
                    Err(refusal) => refused(&refusal),
                })
            }
            TOOL_UNREGISTER => {
                let NameArgs { name } = parse(request.arguments)?;
                Ok(match self.registrar.unregister(&name).await {
                    Ok(removed) => text_result(&json!({"name": name, "removed": removed}), false),
                    Err(refusal) => refused(&refusal),
                })
            }
            TOOL_USE => {
                let NameArgs { name } = parse(request.arguments)?;
                if let Err(refusal) = self.hub.project_generation(&name) {
                    return Ok(refused(&session_refusal(&name, refusal)));
                }
                *self.default_project.lock().unwrap_or_else(PoisonError::into_inner) = Some(name.clone());
                Ok(text_result(
                    &json!({"project": name, "note": "project tools without a `project` argument now act on it"}),
                    false,
                ))
            }
            TOOL_LIST => {
                parse::<NoArgs>(request.arguments)?;
                let projects: Vec<Value> = self.hub.listing().iter().map(status_json).collect();
                Ok(text_result(&json!({"projects": projects}), false))
            }
            TOOL_ADD_CODEBASE => Ok(replied(self.add_codebase(parse(request.arguments)?).await)),
            TOOL_SYNC => Ok(replied(self.sync_project(parse(request.arguments)?))),
            TOOL_LIST_CONFLICTS => Ok(replied(self.list_conflicts(parse(request.arguments)?).await)),
            TOOL_SETTLE_CONFLICT => Ok(replied(self.settle_conflict(parse(request.arguments)?).await)),
            other => Err(McpError::invalid_params(format!("unknown tool {other:?}"), None)),
        }
    }
}
