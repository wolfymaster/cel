//! The MCP endpoint of the server itself, at `/mcp`: tools to register, list and remove the projects
//! it hosts, and `use_project` to work in one of them from the same session. A project's own tools
//! also stay at `/p/<name>/mcp`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use cel_app::CodebaseState;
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
use crate::hub::{Hub, ProjectStatus, SessionRefusal};
use crate::register::{Refusal, RegisterRequest, Registrar};

pub(crate) const HUB_MCP_PATH: &str = crate::runtime::MCP_PATH;

const TOOL_REGISTER: &str = "register_project";
const TOOL_UNREGISTER: &str = "unregister_project";
const TOOL_LIST: &str = "list_projects";
const TOOL_USE: &str = "use_project";
const PROJECT_ARG: &str = "project";
const HUB_TOOLS: [&str; 4] = [TOOL_REGISTER, TOOL_UNREGISTER, TOOL_LIST, TOOL_USE];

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
                        "items": {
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
                        }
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
             saved from (diagram), or why it cannot be read.",
            object(json!({"type": "object", "properties": {}, "additionalProperties": false})),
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
                    properties.insert(
                        PROJECT_ARG.to_owned(),
                        json!({"type": "string", "description": "The project to act on; defaults to the one set by use_project."}),
                    );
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
    /// The handler for `named`, else this session's default project. A handler made for an earlier
    /// start of the project is replaced, so the session never drives an app that was shut down.
    fn handler_for(&self, named: Option<String>) -> Result<Arc<LiveMcp>, Refusal> {
        let name = match named {
            Some(name) => name,
            None => {
                self.default_project.lock().unwrap_or_else(PoisonError::into_inner).clone().ok_or_else(|| Refusal {
                    code: "project_required",
                    message:
                        "name the project: pass `project`, or call use_project to set a default (see list_projects)"
                            .to_owned(),
                })?
            }
        };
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
            other => Err(McpError::invalid_params(format!("unknown tool {other:?}"), None)),
        }
    }
}
