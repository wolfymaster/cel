//! The tool catalogue: wire names, input schemas, typed arguments and handlers. Handlers are
//! plain synchronous functions over the app so they can run on a blocking thread; they hold no
//! business logic, only argument parsing and result mapping.

use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};

use cel_app::{
    Anchor, AnnotationStatus, App, ChatScope, Code, CodebaseCheckouts, Error as AppError, ImpactRequest, NewAnnotation,
    PlanParent, ReleaseView, impact,
};
use cel_core::{
    Author, Clock, Entropy, Id, LifecycleEvent, NewAdr, NewMessage, NewRule, Plan, PlanNodeId, PlanOp, PlanStatus,
    ReleaseOp, RuleName, Topic,
};
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::{JsonObject, Tool};
use schemars::JsonSchema;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::error::ToolError;
use crate::hints::{plan_hints, release_hints};
use crate::render::{
    adr_summary_json, annotation_json, describe_json, diagram_json, diff_json, hits_json, impact_json, layer_json,
    narration_json, plan_summary_json, plan_view_json, release_summary_json, release_view_json, rule_report_json,
};
use crate::wire::{AnchorWire, AnnotateArgs, ListAnnotationsArgs, ResolveAnnotationArgs, SetLayerDescriptionArgs};

pub const TOOL_LIST_LAYERS: &str = "list_layers";
pub const TOOL_CREATE_LAYER: &str = "create_layer";
pub const TOOL_SELECT_LAYER: &str = "select_layer";
pub const TOOL_CREATE_OR_SELECT: &str = "create_or_select";
pub const TOOL_DIAGRAM: &str = "diagram";
pub const TOOL_SEARCH: &str = "search";
pub const TOOL_CHECK_RULES: &str = "check_rules";
pub const TOOL_DIFF: &str = "diff";
pub const TOOL_IMPACT: &str = "impact";
pub const TOOL_DESCRIBE_CODE_CHANGE: &str = "describe_code_change";
pub const TOOL_LINK_BRANCH: &str = "link_branch";
pub const TOOL_UNLINK_BRANCH: &str = "unlink_branch";
pub const TOOL_PROMOTE_LAYER: &str = "promote_layer";
pub const TOOL_PUSH_LAYER: &str = "push_layer";
pub const TOOL_NEW_ID: &str = "new_id";
pub const TOOL_APPLY_OPS: &str = "apply_ops";
pub const TOOL_GENERATE_SPEC: &str = "generate_spec";
pub const TOOL_SET_LAYER_DESCRIPTION: &str = "set_layer_description";
pub const TOOL_ANNOTATE: &str = "annotate";
pub const TOOL_LIST_ANNOTATIONS: &str = "list_annotations";
pub const TOOL_RESOLVE_ANNOTATION: &str = "resolve_annotation";
pub const TOOL_LIST_PLANS: &str = "list_plans";
pub const TOOL_CREATE_PLAN: &str = "create_plan";
pub const TOOL_GET_PLAN: &str = "get_plan";
pub const TOOL_UPDATE_PLAN: &str = "update_plan";
pub const TOOL_PLAN_START: &str = "plan_start";
pub const TOOL_PLAN_DONE: &str = "plan_done";
pub const TOOL_DELETE_PLAN: &str = "delete_plan";
pub const TOOL_PLAN_CHAT: &str = "plan_chat";
pub const TOOL_LIST_RELEASES: &str = "list_releases";
pub const TOOL_CREATE_RELEASE: &str = "create_release";
pub const TOOL_GET_RELEASE: &str = "get_release";
pub const TOOL_UPDATE_RELEASE: &str = "update_release";
pub const TOOL_LIST_ADRS: &str = "list_adrs";
pub const TOOL_GET_ADR: &str = "get_adr";
pub const TOOL_RECORD_ADR: &str = "record_adr";
pub const TOOL_LIST_RULES: &str = "list_rules";
pub const TOOL_PREVIEW_RULE: &str = "preview_rule";
pub const TOOL_SAVE_RULE: &str = "save_rule";
/// The longest a `plan_chat` call waits for the person, so a tool call never outlives a client timeout.
const MAX_CHAT_WAIT_SECONDS: u32 = 55;
/// How often a waiting `plan_chat` looks for a new message.
const CHAT_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// Author recorded for narration when the client's `initialize` carried no usable name and the
/// call names no author.
pub const DEFAULT_AUTHOR: &str = "agent";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LayerNameArgs {
    /// Layer name, e.g. `feat/billing`.
    name: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ImpactArgs {
    /// The codebase the change is in; needed when the project lists several.
    codebase: Option<String>,
    /// Git revision (branch, tag or commit) to compare from; omit for the repository's default branch.
    base: Option<String>,
    /// Git revision to compare to; omit for HEAD.
    head: Option<String>,
    /// Layers composed over the base model, in order; later layers win. Empty uses the base model alone.
    #[serde(default)]
    layers: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NodeSummary {
    /// The node, as `impact` names it (`node:<id>`) or as a bare id.
    node: String,
    /// One or two plain-language sentences on what the change does to this node and why it
    /// matters to a reader of the diagram; no line numbers or file lists, which the diff has.
    summary: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LayerArg {
    /// The layer; omit for the active one.
    layer: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BranchArgs {
    /// The layer; omit for the active one.
    layer: Option<String>,
    /// The codebase the branch is in, by its name in the project.
    codebase: String,
    branch: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DescribeCodeChangeArgs {
    /// The codebase, as for `impact`.
    codebase: Option<String>,
    /// The `base_commit` that `impact` returned, or the same `base` revision it was given; omit
    /// for the repository's default branch.
    base: Option<String>,
    /// The `head_commit` that `impact` returned, or the same `head` revision; omit for HEAD.
    head: Option<String>,
    /// One summary per node of the impact's `nodes`. A node described again is replaced.
    summaries: Vec<NodeSummary>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DiagramArgs {
    /// Id of the node whose children to show; omit for the top level.
    focus: Option<String>,
    /// Layers composed over the base, in order; later layers win. Empty shows the base alone.
    #[serde(default)]
    layers: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CheckRulesArgs {
    /// Layers merged onto the base, in order; later layers win. Empty checks the base alone.
    #[serde(default)]
    layers: Vec<String>,
    /// Names of the rules to run; empty runs every rule of the base.
    #[serde(default)]
    rules: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    /// Text matched against node ids, names, kinds and tags.
    query: String,
    /// Layers composed over the base, in order; later layers win.
    #[serde(default)]
    layers: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DiffArgs {
    /// Layer to show; defaults to the active layer.
    layer: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ApplyOpsArgs {
    /// Ops applied atomically to the active layer, e.g. `{"op": "add_node", "node": {...}}`.
    ops: Vec<Value>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListAdrsArgs {
    /// Id of a node you are about to design or change: only the records that apply to it. Omit for all.
    node: Option<String>,
    /// Include superseded and rejected records.
    #[serde(default)]
    include_retired: bool,
    /// Layers composed over the base, in order; omit for the active layer, if any.
    layers: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetAdrArgs {
    /// Id of the record.
    id: String,
    /// Layers composed over the base, in order; omit for the active layer, if any.
    layers: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PlanNameArgs {
    /// Plan name, e.g. `billing-rework`.
    name: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreatePlanArgs {
    /// Plan name: the key every other plan tool takes.
    name: String,
    /// One-line title.
    title: String,
    /// What the plan is for; omit for none.
    description: Option<String>,
    /// Make this plan the child of a task node of another plan, in one step: when the link is
    /// refused, no plan is created. Use it when a task has several steps of its own.
    parent: Option<PlanParentArgs>,
    /// The release this plan ships with. A top-level plan belongs to one release (create it with
    /// create_release first); a child plan ships with its parent's, so give `release` or `parent`,
    /// not both.
    release: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateReleaseArgs {
    /// Release name: the key every other release tool takes.
    name: String,
    /// One-line title: the feature or release being built.
    title: String,
    /// What the release delivers; omit for none.
    description: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReleaseNameArgs {
    /// Release name.
    name: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UpdateReleaseArgs {
    /// Release name.
    name: String,
    /// Edits applied atomically in order, e.g. `{"op": "add_need", "plan": "ui", "needs": "api"}`.
    ops: Vec<ReleaseOp>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PlanParentArgs {
    /// Name of the plan holding the task.
    plan: String,
    /// Id of the task node in that plan.
    node: PlanNodeId,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UpdatePlanArgs {
    /// Plan name.
    name: String,
    /// Edits applied atomically in order, e.g. `{"op": "add_node", "id": "write-tests", "title": "..."}`.
    ops: Vec<PlanOp>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PlanNodeArgs {
    /// Plan name.
    name: String,
    /// Id of the plan node.
    node: PlanNodeId,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PlanChatArgs {
    /// Plan name: its chat, and those of the plans nested under it. Omit for every plan.
    name: Option<String>,
    /// Instead of `name`: the chats of every plan in this release.
    release: Option<String>,
    /// The `confirm` of your previous call, passed back once you have read those messages. Until
    /// then they count as unread and come back.
    #[serde(default)]
    confirm: BTreeMap<String, u64>,
    /// A message to the person watching the plan: an answer, a question or a status note. Needs
    /// `name`. Omit to only read.
    say: Option<String>,
    /// The id of the message `say` answers. Always give it when you answer one: it keeps the
    /// conversations in this chat apart.
    reply_to: Option<u64>,
    /// The plan node `say` is about, when it answers no message.
    node: Option<PlanNodeId>,
    /// When there is nothing unread, wait up to this many seconds (at most 55) for the person to
    /// write. Use it while a node is blocked on a question.
    wait_seconds: Option<u32>,
}

/// What a handler returns on success.
pub enum Reply {
    Json(Value),
    Text(String),
}

/// Why a call did not produce a reply.
#[derive(Debug)]
pub enum Failure {
    /// The arguments do not match the tool's schema: a protocol error.
    BadArgs(String),
    /// No tool has this name: a protocol error.
    UnknownTool(String),
    /// The request was understood and refused: a tool result with `is_error`.
    Refused(ToolError),
}

impl From<ToolError> for Failure {
    fn from(error: ToolError) -> Self {
        Failure::Refused(error)
    }
}

impl From<AppError> for Failure {
    /// Internal errors are logged and redacted by `ToolError::from`.
    fn from(error: AppError) -> Self {
        Failure::Refused(error.into())
    }
}

/// The app plus the session's active layer, as handlers see them.
///
/// The active layer is a name behind a `Mutex` that is never held across an await or an app
/// call: reads copy the name out, `set_active` replaces it.
pub struct Ctx<'a, C: Clock + Clone, E: Entropy> {
    pub app: &'a App<C, E>,
    /// Where the app's code is; `None` for an app with no repository.
    pub code: Option<&'a CodebaseCheckouts>,
    pub active: &'a Mutex<Option<String>>,
    /// Name the MCP client gave in `initialize`; the author of narration that names none.
    pub client_name: Option<&'a str>,
    /// Whether the client has given up on this call, so a handler that waits can stop.
    pub cancelled: &'a dyn Fn() -> bool,
}

impl<C: Clock + Clone, E: Entropy> Ctx<'_, C, E> {
    /// The code of `codebase`; see `CodebaseCheckouts::code_of`.
    fn code(&self, codebase: Option<&str>) -> Result<Code, Failure> {
        let checkouts = self.code.ok_or_else(ToolError::no_repository)?;
        Ok(checkouts.code_of(&self.app.codebases(), codebase)?)
    }

    pub fn active_name(&self) -> Option<String> {
        // A poisoned lock still holds a whole `Option<String>`: writes are a single assignment.
        self.active.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn require_active(&self) -> Result<String, ToolError> {
        self.active_name().ok_or_else(ToolError::no_active_layer)
    }

    fn layers_or_active(&self, layers: Option<Vec<String>>) -> Vec<String> {
        layers.unwrap_or_else(|| self.active_name().into_iter().collect())
    }

    fn layer_or_active(&self, layer: Option<String>) -> Result<String, ToolError> {
        match layer {
            Some(layer) => Ok(layer),
            None => self.require_active(),
        }
    }

    /// `author` when the call names one (the app refuses it if unusable), else the client's name,
    /// else `DEFAULT_AUTHOR`: a client name is not the caller's to choose, so one that fails the
    /// author rules must not make every narration call fail.
    fn author_or_default(&self, author: Option<String>) -> String {
        let limits = self.app.narration_limits();
        author.unwrap_or_else(|| match self.client_name {
            Some(name) if limits.check_author(name).is_ok() => name.to_owned(),
            _ => DEFAULT_AUTHOR.to_owned(),
        })
    }

    fn plan_reply(&self, plan: &Plan) -> Result<Value, Failure> {
        let tree = self.app.plan_tree(&plan.name)?;
        let parent = self.app.plan_parent(&plan.name)?;
        let adrs = self.app.adrs(&[], None)?;
        let hints = plan_hints(plan, self.active_name().as_deref(), &tree.children, parent.is_none(), &adrs);
        self.app.agent_looked(&ChatScope::Plan(plan.name.clone()), false)?;
        let inbox = self.app.unread_plan_messages(&plan.name)?;
        Ok(plan_view_json(plan, &inbox, &tree.children, parent.as_ref(), &hints))
    }

    fn set_active(&self, name: &str) {
        *self.active.lock().unwrap_or_else(PoisonError::into_inner) = Some(name.to_owned());
    }
}

fn release_reply(view: &ReleaseView) -> Value {
    release_view_json(view, &release_hints(view))
}

type Handler<C, E> = fn(&Ctx<'_, C, E>, JsonObject) -> Result<Reply, Failure>;

#[derive(Clone, Copy)]
enum Shows {
    Always,
    WhenNotTerminal,
}

struct ToolSpec<C: Clock + Clone, E: Entropy> {
    name: &'static str,
    description: &'static str,
    schema: fn() -> Arc<JsonObject>,
    handler: Handler<C, E>,
    shows: Shows,
}

fn schema<T: JsonSchema + std::any::Any>() -> Arc<JsonObject> {
    schema_for_type::<T>()
}

fn parse_args<T: DeserializeOwned>(args: JsonObject) -> Result<T, Failure> {
    serde_json::from_value(Value::Object(args)).map_err(|e| Failure::BadArgs(e.to_string()))
}

/// The fixed tools, as a table from wire name to handler.
fn specs<C: Clock + Clone, E: Entropy>() -> Vec<ToolSpec<C, E>> {
    vec![
        ToolSpec {
            name: TOOL_LIST_LAYERS,
            description: "List every layer with its lifecycle state, and the active layer.",
            schema: schema::<NoArgs>,
            handler: list_layers,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_CREATE_LAYER,
            description: "Create a drafting layer and make it the active layer.",
            schema: schema::<LayerNameArgs>,
            handler: create_layer,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_CREATE_OR_SELECT,
            description: "Make the named layer the active layer, creating it first when it does not exist.",
            schema: schema::<LayerNameArgs>,
            handler: create_or_select,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_SELECT_LAYER,
            description: "Make an existing layer the active layer.",
            schema: schema::<LayerNameArgs>,
            handler: select_layer,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_DIAGRAM,
            description: "One level of the base with the given layers composed over it.",
            schema: schema::<DiagramArgs>,
            handler: diagram,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_CHECK_RULES,
            description: "Run the base's architecture rules over the base, or over the base with the given layers merged onto it. Returns every violation; with layers, also `new_violations`, the ones the base does not have.",
            schema: schema::<CheckRulesArgs>,
            handler: check_rules,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_LIST_RULES,
            description: "The architecture rules of the project and what each flags in the base model: `{rules: [{rule, needs_source, linked_from, problems, violations}]}`. `rule` is the definition, in the shape `save_rule` takes plus `format` and `engine`. `needs_source` rules read source files, which only `cel check --rules` does, so they flag nothing here.",
            schema: schema::<NoArgs>,
            handler: list_rules,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_PREVIEW_RULE,
            description: "What a new or changed architecture rule would flag in the base model, without saving it. Returns the same entry as `list_rules`. Look at `problems` (nodes the rule names that do not exist) and check that `violations` holds what you meant and nothing else.",
            schema: schema::<NewRule>,
            handler: preview_rule,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_SAVE_RULE,
            description: "Add an architecture rule, or replace the one with this name. It applies to every layer and everybody at once, so preview it first and save it only when the person agreed to the rule. Returns the same entry as `preview_rule`. A model kept in the project's repository takes its rules from `.cel/rules/` in a commit instead.",
            schema: schema::<NewRule>,
            handler: save_rule,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_LIST_ADRS,
            description: "Look up the architecture decision records (ADRs): long-term decisions about how the system works, which your design must follow. Call it before any design or architecture choice, with `node` for the part you are changing. Returns `{adrs: [{id, title, status, decided, severity, decision, check, governs, superseded_by}]}`: accepted records, and proposed ones that do not bind yet. They are guidelines and decisions, not a description of the current system.",
            schema: schema::<ListAdrsArgs>,
            handler: list_adrs,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_GET_ADR,
            description: "One architecture decision record in full (decision, reasoning, considerations, assumptions, constraints): `{adr, current, history}`. When the record is superseded, `current` holds the records to follow instead; `history` holds the older records it replaced.",
            schema: schema::<GetAdrArgs>,
            handler: get_adr,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_RECORD_ADR,
            description: "Record an architecture decision on the active layer, when one is made: how services communicate, who owns data, which technology or process is used. Do not record routine implementation choices. To change an earlier decision, name it in `supersedes`: the old record stays as history, so never edit or remove it. Name a `rule` when one checks the decision, and its violations are reported against the record. Use status `proposed` while the person has yet to agree. Returns what get_adr returns.",
            schema: schema::<NewAdr>,
            handler: record_adr,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_SEARCH,
            description: "Find nodes by id, name, kind or tag in the base with the given layers composed over it.",
            schema: schema::<SearchArgs>,
            handler: search,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_DIFF,
            description: "The elements a layer adds, modifies or removes against the base.",
            schema: schema::<DiffArgs>,
            handler: diff,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_IMPACT,
            description: "The nodes a code change touches. Compares the code at two git revisions and maps each \
                          changed file to the diagram's nodes that own it, or are nearest to it, with the symbols \
                          and lines that changed; files no node has a place for come back as unmapped. After \
                          reading it, describe the change to each node with `describe_code_change`, so people \
                          looking at the live diagram see what changed in words.",
            schema: schema::<ImpactArgs>,
            handler: impact_tool,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_DESCRIBE_CODE_CHANGE,
            description: "Write a short plain-language description of what a code change does to each node it \
                          touches, drafted by you from the files and symbols `impact` listed (read the diff if \
                          you need to). The live diagram shows it in the node's code-change note instead of the \
                          changed lines. Use the `base_commit` and `head_commit` from `impact`, one summary per \
                          node, a sentence or two each.",
            schema: schema::<DescribeCodeChangeArgs>,
            handler: describe_code_change,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_LINK_BRANCH,
            description: "Say that the code of a layer is written on a branch of one of the project's codebases. \
                          Link the branch you work on in each codebase, once it is pushed: the layer counts as \
                          merged only when every linked branch is.",
            schema: schema::<BranchArgs>,
            handler: link_branch,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_UNLINK_BRANCH,
            description: "Take a branch off a layer, for one that was linked by mistake or will never be merged.",
            schema: schema::<BranchArgs>,
            handler: unlink_branch,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_PROMOTE_LAYER,
            description: "Fold a drafted layer into the project's model and mark it merged. Do it once the work it \
                          describes is merged, or when the person asks: it changes the diagram everybody sees \
                          and cannot be undone. Refused while a linked branch is not merged. A model kept in \
                          the project's repository changes with a commit there instead (see push_layer); once \
                          that is merged, this marks the layer merged. Ask the person first when push_layer said \
                          `layer_superseded`: what is only in the layer then never reaches the diagram.",
            schema: schema::<LayerArg>,
            handler: promote_layer,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_PUSH_LAYER,
            description: "Push a drafted layer to the project's own repository as a new branch, for a model kept \
                          there. Do it only when the person asks: others see the branch. Returns `{branch, link}`. \
                          It opens no pull request: give the person the link, or the branch when the host named \
                          none. The layer stays open until the branch is merged.",
            schema: schema::<LayerArg>,
            handler: push_layer,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_NEW_ID,
            description: "A fresh, unique element id for a new node or edge.",
            schema: schema::<NoArgs>,
            handler: new_id,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_SET_LAYER_DESCRIPTION,
            description: "Write or replace a layer's description: what the layer is doing. Allowed on any layer in any state.",
            schema: schema::<SetLayerDescriptionArgs>,
            handler: set_layer_description,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_ANNOTATE,
            description: "Add an open annotation (gap, risk, question, decision or note) anchored on a node, an edge or the layer. Returns the annotation with its id. Allowed on any layer in any state.",
            schema: schema::<AnnotateArgs>,
            handler: annotate,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_LIST_ANNOTATIONS,
            description: "A layer's description (with `stale` once the layer's changes moved on) and its annotations (with `orphaned` once the anchor left the model), optionally only those in one status.",
            schema: schema::<ListAnnotationsArgs>,
            handler: list_annotations,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_RESOLVE_ANNOTATION,
            description: "Set an annotation's status: resolved, dismissed, or open (this reopens it). Records who changed it. Returns the annotation.",
            schema: schema::<ResolveAnnotationArgs>,
            handler: resolve_annotation,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_LIST_PLANS,
            description: "List every plan with its progress: `{plans: [{name, title, done, total, parent}]}`, `done` and `total` counting task nodes and `parent` being `{plan, node}` for a child plan, else `null`.",
            schema: schema::<NoArgs>,
            handler: list_plans,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_CREATE_PLAN,
            description: "Create a plan: an ephemeral workflow graph for tracking your work. Give `release` (the release it ships with, made with create_release) unless it is a child plan. It starts with only the `start` and `complete` nodes. When a task has several steps of its own, create a child plan for them with `parent: {plan, node}`: it is created and linked in one step, or not at all. Returns `{plan, ready, progress, children, parent}`.",
            schema: schema::<CreatePlanArgs>,
            handler: create_plan,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_GET_PLAN,
            description: "Read a plan: `{plan, ready, progress, children, parent}`. `ready` lists the ids of the nodes that can be started now (proposed, every predecessor done or skipped); a ready decision is one to decide, not to start. A decided decision holds the option taken in `decision`. `children` summarizes the child plans of its nodes (`{node, name, title, done, total, complete}`) and `parent` is the `{plan, node}` this plan hangs from, or null.",
            schema: schema::<PlanNameArgs>,
            handler: get_plan,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_UPDATE_PLAN,
            description: "Apply a batch of plan ops atomically, all or nothing; returns `{plan, ready, progress, children, parent}`. Ops: add_node, update_node, remove_node, add_edge, remove_edge, set_status, add_ref, link_layer, link_adr and unlink_adr (`{id, adr}`: the architecture decision record the step follows or led to), set_release (`{release}`: move a top-level plan into a release, or null to take it out), link_plan (`{id, plan}`: a task's child plan, or null to unlink), set_description, block (`{id, question}`), add_decision (`{id, question, notes?, options: [{id, label, description?}]}`, two to eight options), add_branch (`{decision, option, to}`: the edge from a decision to what that option leads to; every edge leaving a decision must be one) and decide (`{id, option}`). Deciding marks the decision done and skips (status `skipped`) the steps only the other options lead to; skipped steps count as satisfied and are left out of progress. A decision cannot be marked done with set_status or plan_done, and the person may take it from the browser, which arrives in your inbox. A node whose child plan is not complete cannot be marked done. Adding a task needs `add_node` plus the `add_edge` ops that connect it into a path from `start` to `complete`, in the same batch.",
            schema: schema::<UpdatePlanArgs>,
            handler: update_plan,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_PLAN_START,
            description: "Mark a plan node in progress (shortcut for `set_status`). Refused with `invalid_plan` while a predecessor is not done. Returns `{plan, ready, progress}`.",
            schema: schema::<PlanNodeArgs>,
            handler: plan_start,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_PLAN_DONE,
            description: "Mark a plan node done (shortcut for `set_status`). A task must be in progress first; `complete` marks itself once every step before it is done or skipped, and opens again when you add a task. Refused with `invalid_plan` otherwise. Returns `{plan, ready, progress}`.",
            schema: schema::<PlanNodeArgs>,
            handler: plan_done,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_PLAN_CHAT,
            description: "The chat between you and the person watching your plans in the browser, who cannot reach your terminal. Returns `{messages, confirm, complete, hint?}`: what they wrote that you have not confirmed (`{plan, id, node, reply_to, text, question, picked, at, context}`, `question` being the one it answers and `picked` the option chosen on a decision). Several conversations can run in one chat, so read each message with its `context`: `plan_title` and `release`, `step` (the plan node it is about, with its notes, files and layer), `thread` (the conversation it continues, oldest first) or `recent` (when it starts a new one: the lines just before it, perhaps about other things), and `references` (what it links to). Handle only messages of plans you are working on, and confirm only those. Pass `confirm` back on your next call to mark those read; until then they are sent again, so none is lost. Pass `say` to write to them first: with `reply_to`, the id of the message you answer (one call per message when you answer several), or `node` to start on a plan node. In `say` and in block questions, refer to things with links, which the person can click: `[[step:build]]` (a node of this plan), `[[step:other-plan/build]]`, `[[plan:name]]`, `[[release:name]]` and `[[node:svc-api]]` (a diagram element or decision record). One that leads nowhere is refused with `unknown_reference`. When a node is blocked on a question (op `block` in update_plan), call this with `wait_seconds` (at most 55) in a loop until the person answers. Their answer moves the node back to `proposed`, ready for plan_start; if it is not an answer, reply with `say` and block the node again. A decision needs an option: when their text names one, take it with the decide op. If you ask them anything with `say`, call it again with `wait_seconds` until they reply, then acknowledge and continue.",
            schema: schema::<PlanChatArgs>,
            handler: plan_chat,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_LIST_RELEASES,
            description: "List every release (a feature or release being shipped, which groups related plans): `{releases: [{name, title, status, done, total, plans, shipped_at}]}`. `status` is planned, in_progress, ready or shipped, derived from its plans.",
            schema: schema::<NoArgs>,
            handler: list_releases,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_CREATE_RELEASE,
            description: "Start a release (or feature): the unit of shipping. Create it before its plans, then create_plan with `release` set. Several releases may be open at once; the plans of one release are related and must all be complete before it ships. Returns `{release, status, progress, plans, hints}`.",
            schema: schema::<CreateReleaseArgs>,
            handler: create_release,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_GET_RELEASE,
            description: "Read a release: `{release, status, progress: {done, total}, plans, hints}`. `release.needs` orders its plans (`{plan, needs}`: `plan` finishes after `needs`). `plans` lists its plans, nested ones included, as list_plans shows them. A release is `ready` once every plan is complete and nothing is blocked; a person then signs it off, which you cannot do.",
            schema: schema::<ReleaseNameArgs>,
            handler: get_release,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_UPDATE_RELEASE,
            description: "Apply a batch of release ops atomically, all or nothing; returns what get_release returns. Ops: set_title, set_description, set_layer (`{layer}`: the layer that models the whole release, or null), add_need and remove_need (`{plan, needs}`: both must be plans of the release; no loops). A shipped release refuses every edit.",
            schema: schema::<UpdateReleaseArgs>,
            handler: update_release,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_DELETE_PLAN,
            description: "Delete a plan.",
            schema: schema::<PlanNameArgs>,
            handler: delete_plan,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_APPLY_OPS,
            description: "Apply a batch of ops to the active layer, all or nothing. Refused when the layer is not editable.",
            schema: schema::<ApplyOpsArgs>,
            handler: apply_ops,
            shows: Shows::Always,
        },
        ToolSpec {
            name: TOOL_GENERATE_SPEC,
            description: "Write the implementation spec of the active layer's changes and return it as Markdown text, not JSON.",
            schema: schema::<NoArgs>,
            handler: generate_spec,
            shows: Shows::WhenNotTerminal,
        },
    ]
}

/// The tool table, built once per handler.
pub struct Toolbox<C: Clock + Clone, E: Entropy> {
    specs: Vec<ToolSpec<C, E>>,
}

impl<C: Clock + Clone, E: Entropy> Toolbox<C, E> {
    pub fn new() -> Self {
        Self { specs: specs() }
    }

    /// Names of the tools offered with no active layer.
    pub fn fixed_names(&self) -> Vec<&'static str> {
        let mut names: Vec<&'static str> =
            self.specs.iter().filter(|spec| matches!(spec.shows, Shows::Always)).map(|spec| spec.name).collect();
        names.push(LifecycleEvent::Abandon.as_str());
        names
    }

    /// Every tool the server can run, whatever the active layer's state: a client that reads the tool
    /// list once, at connect, needs all of them listed up front.
    pub fn all_names(&self) -> Vec<&'static str> {
        let mut names: Vec<&'static str> = self.specs.iter().map(|spec| spec.name).collect();
        names.extend(LifecycleEvent::ALL.iter().map(|event| event.as_str()));
        names
    }

    /// Names of the tools offered right now, in listing order: the fixed tools the active layer's
    /// state allows, then one tool per lifecycle event the app accepts for it. `abandon` is always
    /// offered; called where the app refuses it, the call returns the app's refusal.
    pub fn visible_names(&self, ctx: &Ctx<'_, C, E>) -> Result<Vec<&'static str>, AppError> {
        let active = ctx.active_name();
        let mut names = Vec::new();
        for spec in &self.specs {
            let shown = match (spec.shows, &active) {
                (Shows::Always, _) => true,
                (Shows::WhenNotTerminal, Some(layer)) => !ctx.app.layer(layer)?.terminal,
                (Shows::WhenNotTerminal, None) => false,
            };
            if shown {
                names.push(spec.name);
            }
        }
        let mut events = match &active {
            Some(layer) => ctx.app.valid_events(layer)?,
            None => Vec::new(),
        };
        if !events.contains(&LifecycleEvent::Abandon) {
            events.push(LifecycleEvent::Abandon);
        }
        names.extend(events.into_iter().map(LifecycleEvent::as_str));
        Ok(names)
    }

    /// The MCP descriptor of a tool name.
    pub fn descriptor(&self, name: &'static str) -> Option<Tool> {
        if let Some(spec) = self.specs.iter().find(|spec| spec.name == name) {
            return Some(Tool::new(spec.name, spec.description, (spec.schema)()));
        }
        let event = LifecycleEvent::from_str(name).ok()?;
        let description = format!("Take the `{event}` lifecycle step on the active layer.");
        Some(Tool::new(event.as_str(), description, schema::<NoArgs>()))
    }

    /// Runs the tool called `name`. Lifecycle events are dispatched by name even when they are not
    /// listed, so the app's own refusal (a failed guard, an invalid step) reaches the agent.
    pub fn dispatch(&self, ctx: &Ctx<'_, C, E>, name: &str, args: JsonObject) -> Result<Reply, Failure> {
        if let Some(spec) = self.specs.iter().find(|spec| spec.name == name) {
            return (spec.handler)(ctx, args);
        }
        match LifecycleEvent::from_str(name) {
            Ok(event) => take_step(ctx, event, args),
            Err(_) => Err(Failure::UnknownTool(name.to_owned())),
        }
    }
}

fn list_layers<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    parse_args::<NoArgs>(args)?;
    let layers: Vec<Value> = ctx.app.layers()?.iter().map(layer_json).collect();
    Ok(Reply::Json(json!({ "active_layer": ctx.active_name(), "layers": layers })))
}

fn create_layer<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let LayerNameArgs { name } = parse_args(args)?;
    let info = ctx.app.create_layer(&name)?;
    ctx.set_active(&info.name);
    Ok(Reply::Json(layer_json(&info)))
}

fn create_or_select<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let LayerNameArgs { name } = parse_args(args)?;
    let info = match ctx.app.layer(&name) {
        Ok(info) => info,
        Err(AppError::UnknownLayer { .. }) => ctx.app.create_layer(&name)?,
        Err(other) => return Err(other.into()),
    };
    ctx.set_active(&info.name);
    Ok(Reply::Json(layer_json(&info)))
}

fn select_layer<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let LayerNameArgs { name } = parse_args(args)?;
    let info = ctx.app.layer(&name)?;
    ctx.set_active(&info.name);
    Ok(Reply::Json(layer_json(&info)))
}

fn diagram<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let DiagramArgs { focus, layers } = parse_args(args)?;
    let focus = focus.map(|raw| Id::from_str(&raw).map_err(|e| Failure::BadArgs(format!("focus: {e}")))).transpose()?;
    Ok(Reply::Json(diagram_json(&ctx.app.diagram(focus.as_ref(), &layers)?)))
}

fn check_rules<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let CheckRulesArgs { layers, rules } = parse_args(args)?;
    let selection = rules.into_iter().map(RuleName::new).collect::<Result<Vec<_>, _>>().map_err(AppError::from)?;
    let report = ctx.app.check_rules(&layers, &selection)?;
    Ok(Reply::Json(rule_report_json(&report)))
}

fn search<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let SearchArgs { query, layers } = parse_args(args)?;
    Ok(Reply::Json(hits_json(&ctx.app.search(&query, &layers)?)))
}

fn list_adrs<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let ListAdrsArgs { node, include_retired, layers } = parse_args(args)?;
    let node = node.map(|raw| parse_id("node", &raw)).transpose()?;
    let records = ctx.app.adrs(&ctx.layers_or_active(layers), node.as_ref())?;
    let listed: Vec<Value> =
        records.values().filter(|adr| include_retired || !adr.status.is_retired()).map(adr_summary_json).collect();
    Ok(Reply::Json(json!({ "adrs": listed })))
}

fn get_adr<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let GetAdrArgs { id, layers } = parse_args(args)?;
    let view = ctx.app.adr(&ctx.layers_or_active(layers), &parse_id("id", &id)?)?;
    Ok(Reply::Json(json!(view)))
}

fn list_rules<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let NoArgs {} = parse_args(args)?;
    Ok(Reply::Json(json!({ "rules": ctx.app.rules()? })))
}

fn preview_rule<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let rule: NewRule = parse_args(args)?;
    Ok(Reply::Json(json!(ctx.app.preview_rule(rule)?)))
}

fn save_rule<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let rule: NewRule = parse_args(args)?;
    Ok(Reply::Json(json!(ctx.app.save_rule(rule)?)))
}

fn record_adr<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let new: NewAdr = parse_args(args)?;
    let view = ctx.app.record_adr(&ctx.require_active()?, &new)?;
    Ok(Reply::Json(json!(view)))
}

fn impact_tool<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let ImpactArgs { codebase, base, head, layers } = parse_args(args)?;
    let code = ctx.code(codebase.as_deref())?;
    let (base, head) = code.revisions(base.as_deref(), head.as_deref())?;
    // The diagram's nodes are the only model there is here, so it judges both sides.
    let model = ctx.app.composed_model(&layers)?;
    let request = ImpactRequest {
        base: &base,
        head: &head,
        base_model: &model,
        head_model: &model,
        in_scope: None,
        code: &code.scope,
    };
    Ok(Reply::Json(impact_json(&impact(&code.repo, &request)?)?))
}

fn link_branch<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let BranchArgs { layer, codebase, branch } = parse_args(args)?;
    let layer = ctx.layer_or_active(layer)?;
    let branch = ctx.code(Some(&codebase))?.branch(&branch)?;
    Ok(Reply::Json(layer_json(&ctx.app.link_branch(&layer, branch)?)))
}

fn unlink_branch<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let BranchArgs { layer, codebase, branch } = parse_args(args)?;
    let layer = ctx.layer_or_active(layer)?;
    Ok(Reply::Json(layer_json(&ctx.app.unlink_branch(&layer, &codebase, &branch)?)))
}

fn promote_layer<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let LayerArg { layer } = parse_args(args)?;
    let layer = ctx.layer_or_active(layer)?;
    let promoted = ctx.app.promote(&layer)?;
    Ok(Reply::Json(json!({ "promoted": promoted, "layer": layer_json(&ctx.app.layer(&layer)?) })))
}

fn push_layer<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let LayerArg { layer } = parse_args(args)?;
    let pushed = ctx.app.push_layer(&ctx.layer_or_active(layer)?)?;
    Ok(Reply::Json(json!({ "branch": pushed.branch, "link": pushed.link })))
}

fn describe_code_change<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let DescribeCodeChangeArgs { codebase, base, head, summaries } = parse_args(args)?;
    let code = ctx.code(codebase.as_deref())?;
    let (base, head) = code.revisions(base.as_deref(), head.as_deref())?;
    let resolve = |rev: &str| {
        code.repo.resolve_commit(rev).map_err(|error| match error {
            AppError::GitFailed { .. } => AppError::UnknownRevision { rev: rev.to_string() },
            other => other,
        })
    };
    let pair = (resolve(&base)?, resolve(&head)?);
    let summaries = summaries
        .into_iter()
        .map(|NodeSummary { node, summary }| {
            let raw = node.strip_prefix("node:").unwrap_or(&node);
            Ok((parse_id("node", raw)?, summary))
        })
        .collect::<Result<Vec<_>, Failure>>()?;
    let described = ctx.app.set_change_summaries(pair.clone(), summaries)?;
    Ok(Reply::Json(json!({ "base_commit": pair.0, "head_commit": pair.1, "described": described })))
}

fn diff<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let DiffArgs { layer } = parse_args(args)?;
    let layer = ctx.layer_or_active(layer)?;
    let info = ctx.app.layer(&layer)?;
    let new_violations = ctx.app.introduced_violations(std::slice::from_ref(&layer))?.pop().unwrap_or_default();
    Ok(Reply::Json(diff_json(&info, &ctx.app.diff(&layer)?, &new_violations)))
}

fn new_id<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    parse_args::<NoArgs>(args)?;
    Ok(Reply::Json(json!({ "id": ctx.app.next_id()? })))
}

fn apply_ops<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let ApplyOpsArgs { ops } = parse_args(args)?;
    let layer = ctx.require_active()?;
    let applied = ctx.app.apply_raw_ops(&layer, &ops)?;
    let touched: Vec<String> = applied.touched.iter().map(ToString::to_string).collect();
    Ok(Reply::Json(json!({ "layer": layer_json(&applied.layer), "touched": touched })))
}

fn generate_spec<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    parse_args::<NoArgs>(args)?;
    let layer = ctx.require_active()?;
    Ok(Reply::Text(ctx.app.generate_spec(&layer)?))
}

fn parse_id(field: &str, raw: &str) -> Result<Id, Failure> {
    Id::from_str(raw).map_err(|e| Failure::BadArgs(format!("{field}: {e}")))
}

impl AnchorWire {
    fn into_anchor(self) -> Result<Anchor, Failure> {
        Ok(match self {
            Self::Layer => Anchor::Layer,
            Self::Node { id } => Anchor::Node(parse_id("anchor.id", &id)?),
            Self::Edge { id } => Anchor::Edge(parse_id("anchor.id", &id)?),
        })
    }
}

fn set_layer_description<C: Clock + Clone, E: Entropy>(
    ctx: &Ctx<'_, C, E>,
    args: JsonObject,
) -> Result<Reply, Failure> {
    let SetLayerDescriptionArgs { layer, text, author } = parse_args(args)?;
    let layer = ctx.layer_or_active(layer)?;
    let view = ctx.app.set_layer_description(&layer, &text, &ctx.author_or_default(author))?;
    Ok(Reply::Json(describe_json(&layer, &view)))
}

fn annotate<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let AnnotateArgs { layer, anchor, kind, severity, text, author } = parse_args(args)?;
    let layer = ctx.layer_or_active(layer)?;
    let new = NewAnnotation {
        anchor: anchor.into_anchor()?,
        kind: kind.into(),
        severity: severity.into(),
        text,
        author: ctx.author_or_default(author),
    };
    Ok(Reply::Json(annotation_json(&ctx.app.annotate(&layer, new)?)))
}

fn list_annotations<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let ListAnnotationsArgs { layer, status } = parse_args(args)?;
    let layer = ctx.layer_or_active(layer)?;
    let status = status.map(AnnotationStatus::from);
    let mut view = ctx.app.narration(&layer)?;
    if let Some(status) = status {
        view.annotations.retain(|entry| entry.annotation.status == status);
    }
    Ok(Reply::Json(narration_json(&layer, &view)))
}

fn resolve_annotation<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let ResolveAnnotationArgs { layer, id, status, author } = parse_args(args)?;
    let layer = ctx.layer_or_active(layer)?;
    let id = parse_id("id", &id)?;
    let annotation = ctx.app.set_annotation_status(&layer, &id, status.into(), &ctx.author_or_default(author))?;
    Ok(Reply::Json(annotation_json(&annotation)))
}

fn list_plans<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    parse_args::<NoArgs>(args)?;
    Ok(Reply::Json(plan_summary_json(&ctx.app.list_plans()?)))
}

fn create_plan<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let CreatePlanArgs { name, title, description, parent, release } = parse_args(args)?;
    let description = description.unwrap_or_default();
    let plan = match (parent, release) {
        (Some(_), Some(_)) => {
            return Err(ToolError::new(
                "invalid_value",
                "give release or parent, not both: a child plan ships with its parent's release",
            )
            .into());
        }
        (Some(PlanParentArgs { plan, node }), None) => {
            ctx.app.create_child_plan(&PlanParent { plan, node }, &name, &title, &description)?
        }
        (None, Some(release)) => ctx.app.create_release_plan(&release, &name, &title, &description)?,
        (None, None) => ctx.app.create_plan(&name, &title, &description)?,
    };
    Ok(Reply::Json(ctx.plan_reply(&plan)?))
}

fn get_plan<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let PlanNameArgs { name } = parse_args(args)?;
    Ok(Reply::Json(ctx.plan_reply(&ctx.app.get_plan(&name)?)?))
}

fn update_plan<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let UpdatePlanArgs { name, ops } = parse_args(args)?;
    Ok(Reply::Json(ctx.plan_reply(&ctx.app.apply_plan_ops(&name, &ops)?)?))
}

fn set_plan_status<C: Clock + Clone, E: Entropy>(
    ctx: &Ctx<'_, C, E>,
    args: JsonObject,
    status: PlanStatus,
) -> Result<Reply, Failure> {
    let PlanNodeArgs { name, node } = parse_args(args)?;
    let plan = ctx.app.apply_plan_ops(&name, &[PlanOp::SetStatus { id: node, status }])?;
    Ok(Reply::Json(ctx.plan_reply(&plan)?))
}

fn plan_start<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    set_plan_status(ctx, args, PlanStatus::InProgress)
}

fn plan_done<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    set_plan_status(ctx, args, PlanStatus::Done)
}

fn plan_chat<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let PlanChatArgs { name, release, confirm, say, reply_to, node, wait_seconds } = parse_args(args)?;
    let scope = match (&name, release) {
        (Some(_), Some(_)) => return Err(Failure::BadArgs("give name or release, not both".to_owned())),
        (Some(name), None) => ChatScope::Plan(name.clone()),
        (None, Some(release)) => ChatScope::Release(release),
        (None, None) => ChatScope::All,
    };
    ctx.app.confirm_plan_messages(&confirm)?;
    let mut said = None;
    if let Some(text) = say {
        let name = name.ok_or_else(|| Failure::BadArgs("say needs the name of the plan to write in".to_owned()))?;
        let topic = match (reply_to, node) {
            (Some(id), _) => Topic::Message(id),
            (None, Some(node)) => Topic::Step(node),
            (None, None) => Topic::General,
        };
        let plan = ctx.app.post_plan_message(&name, &NewMessage::new(Author::Agent, topic, text))?;
        said = plan.messages.last().map(|message| message.id);
    }
    let polls = wait_seconds.unwrap_or(0).min(MAX_CHAT_WAIT_SECONDS) * 2;
    ctx.app.agent_looked(&scope, polls > 0)?;
    let (mut inbox, mut waited) = (ctx.app.plan_inbox(&scope)?, 0);
    while inbox.messages.is_empty() && waited < polls && !(ctx.cancelled)() {
        std::thread::sleep(CHAT_POLL);
        waited += 1;
        inbox = ctx.app.plan_inbox(&scope)?;
    }
    if polls > 0 {
        ctx.app.agent_looked(&scope, false)?;
    }
    let mut reply = json!({
        "messages": inbox.messages,
        "confirm": inbox.confirmation(),
        "complete": inbox.complete,
    });
    if let Some(id) = said {
        reply["said"] = json!(id);
    }
    if !inbox.messages.is_empty() {
        reply["hint"] = json!(
            "read each message with its context: context.step is what it is about and context.thread the conversation it continues. Answer each one separately with plan_chat say and reply_to its id, passing confirm back, then carry on from what they wrote"
        );
    } else if polls > 0 && !inbox.complete {
        reply["hint"] = json!("no answer yet: call plan_chat again with wait_seconds until the person replies");
    }
    Ok(Reply::Json(reply))
}

fn list_releases<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    parse_args::<NoArgs>(args)?;
    Ok(Reply::Json(release_summary_json(&ctx.app.list_releases()?)))
}

fn create_release<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let CreateReleaseArgs { name, title, description } = parse_args(args)?;
    let view = ctx.app.create_release(&name, &title, &description.unwrap_or_default())?;
    Ok(Reply::Json(release_reply(&view)))
}

fn get_release<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let ReleaseNameArgs { name } = parse_args(args)?;
    Ok(Reply::Json(release_reply(&ctx.app.get_release(&name)?)))
}

fn update_release<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let UpdateReleaseArgs { name, ops } = parse_args(args)?;
    Ok(Reply::Json(release_reply(&ctx.app.update_release(&name, &ops)?)))
}

fn delete_plan<C: Clock + Clone, E: Entropy>(ctx: &Ctx<'_, C, E>, args: JsonObject) -> Result<Reply, Failure> {
    let PlanNameArgs { name } = parse_args(args)?;
    ctx.app.delete_plan(&name)?;
    Ok(Reply::Json(json!({ "deleted": name })))
}

fn take_step<C: Clock + Clone, E: Entropy>(
    ctx: &Ctx<'_, C, E>,
    event: LifecycleEvent,
    args: JsonObject,
) -> Result<Reply, Failure> {
    parse_args::<NoArgs>(args)?;
    let layer = ctx.require_active()?;
    ctx.app.transition(&layer, event)?;
    let info = ctx.app.layer(&layer)?;
    let next: Vec<&str> = ctx.app.valid_events(&layer)?.into_iter().map(LifecycleEvent::as_str).collect();
    Ok(Reply::Json(json!({ "layer": layer_json(&info), "valid_events": next })))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use cel_app::{OsEntropy, SystemClock};

    use super::*;

    #[test]
    fn test_plan_chat_stops_waiting_when_the_client_cancels() {
        let app = cel_app::App::new(
            Arc::new(cel_app::InMemoryLayerStore::new()),
            Arc::new(cel_app::NeverMerged),
            SystemClock::new().expect("clock"),
            OsEntropy::new().expect("entropy"),
            cel_app::AppConfig::default(),
        )
        .expect("app");
        let active = Mutex::new(None);
        let ctx = Ctx { app: &app, code: None, active: &active, client_name: None, cancelled: &|| true };
        let args = json!({"wait_seconds": MAX_CHAT_WAIT_SECONDS}).as_object().expect("object").clone();
        let started = std::time::Instant::now();
        assert!(matches!(plan_chat(&ctx, args), Ok(Reply::Json(_))));
        assert!(started.elapsed() < CHAT_POLL * 2, "a cancelled wait returns at once");
    }

    #[test]
    fn test_fixed_tool_names_are_unique_and_disjoint_from_events() {
        let toolbox = Toolbox::<SystemClock, OsEntropy>::new();
        let all: Vec<&str> = toolbox.specs.iter().map(|spec| spec.name).collect();
        assert_eq!(all.iter().collect::<BTreeSet<_>>().len(), all.len(), "duplicate tool name");
        for event in LifecycleEvent::ALL {
            assert!(!all.contains(&event.as_str()), "{event} collides with a fixed tool");
        }
        let fixed = toolbox.fixed_names();
        for plan_tool in [
            TOOL_LIST_PLANS,
            TOOL_CREATE_PLAN,
            TOOL_GET_PLAN,
            TOOL_UPDATE_PLAN,
            TOOL_PLAN_START,
            TOOL_PLAN_DONE,
            TOOL_DELETE_PLAN,
            TOOL_PLAN_CHAT,
            TOOL_LIST_RELEASES,
            TOOL_CREATE_RELEASE,
            TOOL_GET_RELEASE,
            TOOL_UPDATE_RELEASE,
        ] {
            assert!(fixed.contains(&plan_tool), "{plan_tool} is not a fixed tool");
        }
    }
}
