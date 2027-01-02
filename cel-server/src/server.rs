//! HTTP surface: the page, the vendored Datastar script and the SSE stream.
//!
//! View state is held by Datastar signals in the browser: `layers` (active layers, in toggle
//! order, which is composition order), `focus` (the drilled-into node, empty for the top) and
//! `rules` (whether rule violations are drawn), `selected` (the element picked in the sidebar,
//! `node:<id>` or `edge:<id>`, empty for none) and `sidebarLimit` (rows per layer the sidebar
//! shows). The page re-opens `/stream` whenever one changes, and Datastar sends the signals in the
//! `datastar` query parameter. Re-opening costs one wholesale snapshot (a few KB) and keeps the
//! server free of per-session state: a stream is a pure function of the query plus the app, so a
//! reconnect needs no special handling. Node positions are the only shared state, held in
//! `Layout` so they survive the re-open.
//!
//! The address bar names the level and the layers: `/` is the top level and `/node/<id>` the
//! diagram of one node, each with a `layer` query parameter per active layer in composition order
//! (`/node/api?layer=feat%2Fx&layer=exp`). A page request opens on the view its URL names, with
//! unknown layers dropped and a focus that is gone replaced by the top level; with no parameters it
//! opens on the top level with no layers. The page keeps the URL in step with the signals, and each
//! navigation (a drill, Back, a layer toggle) opens a browser history entry, so the browser's back
//! and forward walk the views.
//!
//! A focus is laid out from the union of what every loaded source shows there: the base alone,
//! each layer alone, and all layers together, plus the requested view itself. Toggling layers
//! therefore never moves anything; only a change to a source (an edit, a new base) does. The
//! view is in the union for the rare combination of several layers that shows a node none of
//! those compositions has, such as a node one layer moves under a parent another layer adds;
//! such a view can shift the layout of its focus once.
//!
//! A view that cannot render (an unknown layer, a focus that no longer exists) is answered with
//! a signal patch that resets it, not an HTTP error: the page retries failed streams, and a
//! reset changes the signals, which re-opens the stream with a view that works.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::extract::rejection::{FormRejection, JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json};

use cel_app::{
    BranchConflicts, BranchName, CodeChange, CodebaseCheckouts, CodebaseState, ConflictDesk, ConflictTarget, ContentId,
    Decisions, Describes, Error as AppError, Keep, LayerInfo, LiveApp, NarrationView, OriginFetch, ReleaseView,
    RuleView, WorktreeMark, display_location, is_access_failure, is_ssh,
};
use cel_core::{
    Author, Codebase, Error as CoreError, Id, Layer, NewMessage, PlanNodeKind, PlanStatus, Ref, RuleName, Topic,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

use crate::adr_page::{self, ADR_ROWS_ROUTE, ADRS_ROUTE};
use crate::badge::StoreBadge;
use crate::base::Base;
use crate::chat_panel::{self, ChatView};
use crate::config::StreamConfig;
use crate::conflicts_page::{self, CONFLICTS_ROUTE, SETTLE_ROUTE};
use crate::error::Error;
use crate::impact::{ImpactSignals, ImpactState, files_by_node, results_html, touches};
use crate::layered::LayeredEngine;
use crate::layout::{Drawing, Layout, LayoutConfig, LayoutEngine, LayoutTree};
use crate::narration::{LayerNarration, badge_notes, banner_html};
use crate::page;
use crate::plan_page;
use crate::release_page;
use crate::render::{Fragments, Overlays, render};
use crate::rules_page::{
    self, NEW_RULE_ROUTE, Outcome, RULE_PREVIEW_ROUTE, RULE_ROWS_ROUTE, RULE_SAVE_ROUTE, RULES_ROUTE, RuleForm,
};
use crate::scene::{Role, World, scene};
use crate::sidebar::{
    LayerInput, RulesState, SIDEBAR_ROW_CAP, SidebarInputs, clamp_row_limit, sidebar_html, sidebar_view,
};
use crate::ssh_keys_page::{Holds, Pull, SshRepository};
use crate::stream;

const DATASTAR_JS: &str = include_str!("../assets/datastar.js");
/// The script is vendored at a pinned version, so a browser may keep it for an hour.
const DATASTAR_CACHE_CONTROL: &str = "public, max-age=3600";

/// What `/stream` reads from the Datastar signals; a missing parameter means the top level with
/// no layers.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct StreamSignals {
    layers: Vec<String>,
    focus: String,
    /// The Rules toggle; rule violations are drawn unless it is off.
    rules: bool,
    /// The element picked in the sidebar, as `node:<id>` or `edge:<id>`; empty for none.
    selected: String,
    /// Rows per layer the sidebar is asked to show.
    #[serde(rename = "sidebarLimit")]
    sidebar_limit: u32,
}

impl Default for StreamSignals {
    fn default() -> Self {
        Self {
            layers: Vec::new(),
            focus: String::new(),
            rules: true,
            selected: String::new(),
            sidebar_limit: SIDEBAR_ROW_CAP as u32,
        }
    }
}

#[derive(Deserialize)]
struct DatastarParam {
    datastar: Option<String>,
}

/// One validated request for a level of the composed model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    pub focus: Option<Id>,
    pub layers: Vec<String>,
    /// Whether rule violations are drawn.
    pub rules: bool,
    /// The element ringed in the diagram when the focus draws it.
    pub selected: Option<Ref>,
    /// Rows per layer in the sidebar, within `SIDEBAR_ROW_CAP` and `SIDEBAR_ROW_HARD_MAX`.
    pub sidebar_limit: usize,
}

impl View {
    /// A view with nothing selected and the sidebar's first page of rows.
    pub fn new(focus: Option<Id>, layers: Vec<String>, rules: bool) -> Self {
        Self { focus, layers, rules, selected: None, sidebar_limit: SIDEBAR_ROW_CAP }
    }
}

impl TryFrom<StreamSignals> for View {
    type Error = Error;

    fn try_from(signals: StreamSignals) -> Result<Self, Error> {
        let focus = if signals.focus.is_empty() { None } else { Some(Id::new(signals.focus)?) };
        let selected = if signals.selected.is_empty() { None } else { Some(signals.selected.parse::<Ref>()?) };
        Ok(Self {
            focus,
            layers: signals.layers,
            rules: signals.rules,
            selected,
            sidebar_limit: clamp_row_limit(signals.sidebar_limit as usize),
        })
    }
}

impl Error {
    /// The request named a view that does not exist (a layer, a focus), as opposed to the server failing.
    pub fn is_bad_view(&self) -> bool {
        matches!(
            self,
            Self::Core(_)
                | Self::App(AppError::Core(CoreError::UnknownNode(_)))
                | Self::App(AppError::UnknownLayer(_))
                | Self::App(AppError::DuplicateLayer(_))
        )
    }

    /// What a viewer may be told about this failure: the failure itself when it is theirs to fix,
    /// otherwise only that the server logged it, since the detail can carry paths or git output.
    pub(crate) fn for_viewers(&self) -> String {
        if self.status_and_code().0.is_server_error() {
            "the change could not be worked out; the server logged why".to_owned()
        } else {
            self.to_string()
        }
    }

    /// The request named a revision that is not one.
    fn is_bad_revision(&self) -> bool {
        matches!(
            self,
            Self::App(
                AppError::InvalidRev { .. }
                    | AppError::UnknownRevision { .. }
                    | AppError::BranchNotFound(_)
                    | AppError::NoDefaultBranch
            )
        )
    }

    pub(crate) fn status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            Self::BadSignals(_) => (StatusCode::BAD_REQUEST, "invalid_signals"),
            Self::Core(CoreError::UnknownAdr(_)) => (StatusCode::NOT_FOUND, "unknown_adr"),
            Self::NoRepository => (StatusCode::CONFLICT, "no_repository"),
            Self::App(AppError::UnknownPlan(_)) => (StatusCode::NOT_FOUND, "unknown_plan"),
            Self::App(AppError::InvalidPlan(cel_core::PlanError::DecisionTaken(_))) => {
                (StatusCode::CONFLICT, "decision_taken")
            }
            Self::App(AppError::InvalidPlan(
                cel_core::PlanError::NotADecision(_)
                | cel_core::PlanError::UnknownOption { .. }
                | cel_core::PlanError::UnknownNode(_),
            )) => (StatusCode::BAD_REQUEST, "invalid_decision"),
            Self::App(AppError::InvalidPlan(cel_core::PlanError::UnknownMessage(_))) => {
                (StatusCode::NOT_FOUND, "unknown_message")
            }
            Self::App(AppError::InvalidPlan(_)) => (StatusCode::BAD_REQUEST, "invalid_plan_name"),
            Self::App(AppError::UnknownRelease(_)) => (StatusCode::NOT_FOUND, "unknown_release"),
            Self::App(AppError::InvalidRelease(cel_core::ReleaseError::Shipped) | AppError::ReleaseShipped(_)) => {
                (StatusCode::CONFLICT, "release_shipped")
            }
            Self::App(AppError::SshKeyRefused(_)) => (StatusCode::BAD_REQUEST, "ssh_key_refused"),
            Self::App(AppError::InvalidRelease(_)) => (StatusCode::BAD_REQUEST, "invalid_release"),
            Self::App(AppError::ReleaseNotReady { .. }) => (StatusCode::CONFLICT, "release_not_ready"),
            Self::App(
                AppError::UnknownCodebase(_)
                | AppError::CodebaseRequired(_)
                | AppError::Core(CoreError::InvalidCodebase { .. }),
            ) => (StatusCode::BAD_REQUEST, "invalid_codebase"),
            Self::App(AppError::BranchNotLinked { .. }) => (StatusCode::NOT_FOUND, "branch_not_linked"),
            Self::App(AppError::LayerTerminal { .. }) => (StatusCode::CONFLICT, "layer_terminal"),
            Self::App(AppError::BranchLayerNotEditable { .. }) => (StatusCode::CONFLICT, "layer_not_editable"),
            Self::App(AppError::CodeNotMerged { .. }) => (StatusCode::CONFLICT, "code_not_merged"),
            Self::App(AppError::LayerDoesNotFit { .. }) => (StatusCode::CONFLICT, "layer_does_not_fit"),
            Self::App(AppError::StoreInCodebase { .. }) => (StatusCode::CONFLICT, "store_in_codebase"),
            Self::App(AppError::ModelNotOwned) => (StatusCode::CONFLICT, "model_not_owned"),
            Self::App(AppError::PushNotSetUp) => (StatusCode::CONFLICT, "push_not_set_up"),
            Self::App(AppError::NothingToPush { .. }) => (StatusCode::CONFLICT, "nothing_to_push"),
            Self::App(AppError::LayerSuperseded { .. }) => (StatusCode::CONFLICT, "layer_superseded"),
            Self::App(AppError::LayerNotPushed { .. }) => (StatusCode::CONFLICT, "layer_not_pushed"),
            Self::App(AppError::StaleVersion { .. }) => (StatusCode::CONFLICT, "stale_version"),
            Self::App(AppError::TooManyBranches { .. }) => (StatusCode::BAD_REQUEST, "too_many_branches"),
            Self::App(AppError::CodebaseNotCloned(_) | AppError::NoCloneDir) => {
                (StatusCode::CONFLICT, "codebase_not_cloned")
            }
            Self::App(
                AppError::ConflictNotOpen { .. }
                | AppError::ConflictMoved { .. }
                | AppError::ConflictStillNeeded { .. }
                | AppError::StaleModel { .. }
                | AppError::WorkingStateChanged { .. },
            ) => (StatusCode::CONFLICT, "model_conflict"),
            Self::App(AppError::Rules(cel_rules::Error::UnknownRule(_))) => (StatusCode::NOT_FOUND, "unknown_rule"),
            Self::App(
                AppError::Rules(cel_rules::Error::BadGlob { .. })
                | AppError::Core(
                    CoreError::ReservedRuleName(_)
                    | CoreError::EmptyRuleMessage(_)
                    | CoreError::EmptyRuleWhen(_)
                    | CoreError::EmptyRuleClause(_)
                    | CoreError::EmptyRuleGlobs(_)
                    | CoreError::RuleCodebaseUnused(_),
                ),
            ) => (StatusCode::BAD_REQUEST, "invalid_rule"),
            _ if self.is_bad_revision() => (StatusCode::BAD_REQUEST, "invalid_revision"),
            _ if self.is_bad_view() => (StatusCode::BAD_REQUEST, "invalid_view"),
            _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        }
    }
}

/// The one error shape every route answers with.
pub(crate) fn envelope(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(json!({"error": {"code": code, "message": message}}))).into_response()
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, code) = self.status_and_code();
        if status.is_server_error() {
            tracing::error!(error = %self, "request failed");
        }
        envelope(status, code, &self.to_string())
    }
}

/// Area slug to the `#rrggbb` colour the base manifest declares for it.
pub type AreaColours = Arc<BTreeMap<String, String>>;

/// Layer name to how the linked worktree it is read from looks; layers from git have none.
pub type WorktreeMarks = Arc<BTreeMap<String, WorktreeMark>>;

/// Codebase name to how it stands, for the codebases the base manifest lists.
pub(crate) type CodebaseStates = BTreeMap<String, CodebaseState>;

/// Links a branch to a layer (`POST`) and takes it off (`DELETE`).
const BRANCHES_ROUTE: &str = "/branches";
/// Folds a drafted layer into the model.
const PROMOTE_ROUTE: &str = "/promote";
const PUSH_ROUTE: &str = "/push";
/// Set by the page's own library (`datastar.js`) on every request it makes.
const PAGE_REQUEST_HEADER: &str = "datastar-request";

/// Codebase name to the names of its branches, for the codebases whose code can be read.
pub(crate) type CodebaseBranches = BTreeMap<String, BTreeSet<String>>;

/// Everything handlers share. Cheap to clone.
#[derive(Clone)]
pub struct ServerState {
    app: Arc<LiveApp>,
    layout: Arc<Mutex<Layout>>,
    layout_config: Arc<LayoutConfig>,
    stream: StreamConfig,
    area_colours: Arc<watch::Sender<AreaColours>>,
    store_badge: Arc<watch::Sender<Option<StoreBadge>>>,
    worktree_marks: Arc<watch::Sender<WorktreeMarks>>,
    impact: Arc<watch::Sender<ImpactState>>,
    /// The codebases the base manifest lists.
    codebases: Arc<watch::Sender<Vec<Codebase>>>,
    codebase_states: Arc<watch::Sender<CodebaseStates>>,
    describes: Arc<watch::Sender<Vec<Describes>>>,
    origin: Arc<watch::Sender<Option<OriginFetch>>>,
    codebase_branches: Arc<watch::Sender<CodebaseBranches>>,
    /// Wakes whoever follows the repositories and the store's remote.
    looks: Arc<watch::Sender<()>>,
    /// Where the app's code is; `None` for a server over fixed sources.
    code: Option<CodebaseCheckouts>,
    /// Where conflicts with the store's remote are settled; `None` without a remote.
    conflicts: Option<ConflictDesk>,
    base: Base,
    shutdown: CancellationToken,
}

impl ServerState {
    /// A server that lays diagrams out with the `LayeredEngine`.
    pub fn new(app: Arc<LiveApp>, layout: LayoutConfig, stream: StreamConfig) -> Result<Self, Error> {
        let engine = Arc::new(LayeredEngine::new(&layout));
        Self::with_engine(app, layout, engine, stream)
    }

    pub fn with_engine(
        app: Arc<LiveApp>,
        layout: LayoutConfig,
        engine: Arc<dyn LayoutEngine>,
        stream: StreamConfig,
    ) -> Result<Self, Error> {
        stream.validate().map_err(Error::StreamConfig)?;
        let cache = Layout::new(layout.clone(), engine)?;
        Ok(Self {
            app,
            layout: Arc::new(Mutex::new(cache)),
            layout_config: Arc::new(layout),
            stream,
            area_colours: Arc::new(watch::Sender::new(AreaColours::default())),
            store_badge: Arc::new(watch::Sender::new(None)),
            worktree_marks: Arc::new(watch::Sender::new(WorktreeMarks::default())),
            impact: Arc::new(watch::Sender::new(ImpactState::default())),
            codebases: Arc::new(watch::Sender::new(Vec::new())),
            codebase_states: Arc::new(watch::Sender::new(CodebaseStates::new())),
            describes: Arc::new(watch::Sender::new(Vec::new())),
            origin: Arc::new(watch::Sender::new(None)),
            codebase_branches: Arc::new(watch::Sender::new(CodebaseBranches::new())),
            looks: Arc::new(watch::Sender::new(())),
            code: None,
            conflicts: None,
            base: Base::root(),
            shutdown: CancellationToken::new(),
        })
    }

    /// This server's code is where `code` finds it, so a viewer can ask what a change between two
    /// revisions touches.
    pub fn with_code(mut self, code: CodebaseCheckouts) -> Self {
        self.code = Some(code);
        self
    }

    /// Conflicts with the store's remote are listed and settled through `desk`.
    pub fn with_conflicts(mut self, desk: ConflictDesk) -> Self {
        self.conflicts = Some(desk);
        self
    }

    /// The same project's pages served under `base`: its views, streams and shutdown are shared.
    pub(crate) fn with_base(&self, base: Base) -> Self {
        Self { base, ..self.clone() }
    }

    /// This server's shutdown token is `parent`'s child, so cancelling the parent ends its streams.
    pub(crate) fn under(mut self, parent: &CancellationToken) -> Self {
        self.shutdown = parent.child_token();
        self
    }

    pub(crate) fn base(&self) -> &Base {
        &self.base
    }

    /// What the viewers currently see of the last code-change request.
    pub fn impact_state(&self) -> ImpactState {
        self.impact.borrow().clone()
    }

    /// Replaces the code-change overlay and returns whether it differs, in which case open streams
    /// re-render.
    pub fn set_impact(&self, state: ImpactState) -> bool {
        self.impact.send_if_modified(|current| {
            let changed = *current != state;
            if changed {
                *current = state;
            }
            changed
        })
    }

    /// Reads the change between the revisions `signals` name, which each view then maps onto its own
    /// layers. Shells out to git and extracts both revisions: call it on a blocking thread.
    pub(crate) fn compute_impact(&self, signals: &ImpactSignals) -> Result<CodeChange, Error> {
        let checkouts = self.code.as_ref().ok_or(Error::NoRepository)?;
        let named = |text: &str| Some(text.trim().to_owned()).filter(|t| !t.is_empty());
        let code = checkouts.code_of(&self.app.codebases(), named(&signals.impact_codebase).as_deref())?;
        let (base, head) =
            code.revisions(named(&signals.impact_base).as_deref(), named(&signals.impact_head).as_deref())?;
        let (change, warnings) = CodeChange::read(&code.repo, &base, &head, None, &code.scope)?;
        for warning in &warnings {
            tracing::warn!(warning, "reading code for the impact");
        }
        Ok(change)
    }

    /// Sets the colours the base manifest declares for its areas, keyed by area slug, and returns
    /// whether they differ from the current ones, in which case open streams re-render.
    ///
    /// In repo mode the manifest is only known once a refresh has returned, after that refresh's
    /// layer events woke the streams, so a manifest change renders once with the old colours and
    /// again with the new ones.
    pub fn set_area_colours(&self, colours: BTreeMap<String, String>) -> bool {
        self.area_colours.send_if_modified(|current| {
            let changed = **current != colours;
            if changed {
                *current = Arc::new(colours);
            }
            changed
        })
    }

    /// Sets the store indicator the page header shows (`None`: there is no store to show, as in a
    /// fixed-sources server), and returns whether it changed, in which case open streams patch it.
    pub fn set_store_badge(&self, badge: Option<StoreBadge>) -> bool {
        self.store_badge.send_if_modified(|current| {
            let changed = *current != badge;
            if changed {
                *current = badge;
            }
            changed
        })
    }

    pub(crate) fn store_badge(&self) -> Option<StoreBadge> {
        self.store_badge.borrow().clone()
    }

    pub(crate) fn store_badges(&self) -> watch::Receiver<Option<StoreBadge>> {
        self.store_badge.subscribe()
    }

    /// Sets how the last fetch of the project's own repository went.
    pub(crate) fn set_origin(&self, origin: Option<&OriginFetch>) {
        self.origin.send_if_modified(|current| {
            let changed = current.as_ref() != origin;
            if changed {
                *current = origin.cloned();
            }
            changed
        });
    }

    pub(crate) fn origins(&self) -> watch::Receiver<Option<OriginFetch>> {
        self.origin.subscribe()
    }

    /// Every repository of the project with an SSH address and how its last pull went.
    pub(crate) fn ssh_repositories(&self) -> Vec<SshRepository> {
        let done_or = |problem: Option<&str>| problem.map_or(Pull::Done, |problem| Pull::Failed(problem.to_owned()));
        let of = |holds, url: &str, pull| {
            is_ssh(url).then(|| SshRepository { holds, address: display_location(url, None), pull })
        };
        let origin = self
            .origin
            .borrow()
            .as_ref()
            .and_then(|origin| of(Holds::Project, &origin.url, done_or(origin.problem.as_deref())));
        let model = self.store_badge.borrow().as_ref().and_then(|badge| {
            // The problem can also be conflicts to settle, which is not about pulling.
            let problem = badge.standing().problem.as_deref().filter(|problem| is_access_failure(problem));
            of(Holds::Model, badge.location(), done_or(problem))
        });
        let states = self.codebase_states.borrow();
        let codebases = self.codebases.borrow();
        let codebases = codebases.iter().filter_map(|codebase| {
            let pull = match states.get(&codebase.name) {
                None | Some(CodebaseState::Pending) => Pull::Pending,
                Some(state) => done_or(state.problem()),
            };
            of(Holds::Codebase(codebase.name.clone()), &codebase.repo, pull)
        });
        origin.into_iter().chain(codebases).chain(model).collect()
    }

    /// Receivers of the area colours, worktree marks and store indicator, for one stream.
    pub(crate) fn decorations(&self) -> stream::Decorations {
        stream::Decorations {
            colours: self.area_colours.subscribe(),
            marks: self.worktree_marks.subscribe(),
            badge: self.store_badge.subscribe(),
            impact: self.impact.subscribe(),
            branches: self.codebase_branches.subscribe(),
        }
    }

    /// Sets how each worktree layer looks and returns whether that differs from before, in which
    /// case open streams re-render their layer buttons and sidebar. The marks change on their own
    /// (an activity pulse ends), so they get their own wake-up, like the area colours.
    pub fn set_worktree_marks(&self, marks: BTreeMap<String, WorktreeMark>) -> bool {
        self.worktree_marks.send_if_modified(|current| {
            let changed = **current != marks;
            if changed {
                *current = Arc::new(marks);
            }
            changed
        })
    }

    /// Sets the codebases the base manifest lists; whoever follows them starts over when they differ.
    pub(crate) fn set_codebases(&self, codebases: &[Codebase]) {
        self.codebases.send_if_modified(|current| {
            let changed = *current != codebases;
            if changed {
                *current = codebases.to_vec();
            }
            changed
        });
    }

    pub(crate) fn codebases(&self) -> watch::Receiver<Vec<Codebase>> {
        self.codebases.subscribe()
    }

    /// Asks for the project, its codebases and its store's remote to be fetched now rather than when
    /// they are next due. Returns before that is done.
    pub(crate) fn look_now(&self) {
        self.looks.send_replace(());
    }

    pub(crate) fn looks(&self) -> watch::Receiver<()> {
        self.looks.subscribe()
    }

    /// The conflicts of the store with its remote; `None` for a store without one.
    pub(crate) async fn open_conflicts(&self) -> Result<Option<Vec<BranchConflicts>>, Error> {
        let Some(desk) = self.conflicts.clone() else {
            return Ok(None);
        };
        Ok(Some(tokio::task::spawn_blocking(move || desk.open()).await.map_err(Error::RenderTask)??))
    }

    /// Settles one conflict, see `ConflictDesk::settle`; `false` for a store without a remote.
    pub(crate) async fn settle_conflict(
        &self,
        branch: BranchName,
        target: ConflictTarget,
        keep: Keep,
        seen: Option<ContentId>,
    ) -> Result<bool, Error> {
        let Some(desk) = self.conflicts.clone() else {
            return Ok(false);
        };
        tokio::task::spawn_blocking(move || desk.settle(&branch, &target, keep, seen.as_ref()))
            .await
            .map_err(Error::RenderTask)??;
        Ok(true)
    }

    /// Sets the commits the base model describes.
    pub(crate) fn set_describes(&self, describes: &[Describes]) {
        self.describes.send_if_modified(|current| {
            let changed = *current != describes;
            if changed {
                *current = describes.to_vec();
            }
            changed
        });
    }

    pub(crate) fn describes(&self) -> watch::Receiver<Vec<Describes>> {
        self.describes.subscribe()
    }

    /// Changes how the codebases stand and returns whether that made a difference.
    pub(crate) fn update_codebase_states(&self, update: impl FnOnce(&mut CodebaseStates)) -> bool {
        self.codebase_states.send_if_modified(|current| {
            let before = current.clone();
            update(current);
            *current != before
        })
    }

    /// Sets the names of the branches `codebase` has.
    pub(crate) fn set_codebase_branches(&self, codebase: &str, names: BTreeSet<String>) {
        self.codebase_branches.send_if_modified(|current| {
            let changed = current.get(codebase) != Some(&names);
            if changed {
                current.insert(codebase.to_owned(), names);
            }
            changed
        });
    }

    /// Branches that share the layer's name, in repositories none of its linked branches is in.
    fn suggested_branches(&self, layer: &LayerInfo) -> Vec<(String, String)> {
        if layer.terminal {
            return Vec::new();
        }
        let listed = self.app.codebases();
        let branches = self.codebase_branches.borrow();
        let name = layer.name.strip_prefix("origin/").unwrap_or(&layer.name);
        let linked = |repo: &str| {
            let here = |codebase: &str| listed.iter().any(|c| c.name == codebase && c.repo == repo);
            layer.branches.iter().any(|branch| here(&branch.codebase))
        };
        listed
            .iter()
            .filter(|codebase| branches.get(&codebase.name).is_some_and(|names| names.contains(name)))
            .filter(|codebase| !linked(&codebase.repo))
            .map(|codebase| (codebase.name.clone(), name.to_owned()))
            .collect()
    }

    pub(crate) fn codebase_states(&self) -> watch::Receiver<CodebaseStates> {
        self.codebase_states.subscribe()
    }

    pub fn app(&self) -> &Arc<LiveApp> {
        &self.app
    }

    /// Cancelling it ends every open stream, which lets a graceful shutdown finish.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    pub(crate) fn shutdown(&self) -> &CancellationToken {
        &self.shutdown
    }

    /// Draws `view`. Statuses come from the app's diagrams of every level the view shows; the
    /// geometry from the shared layout of the view's focus.
    pub fn render_view(&self, view: &View) -> Result<Fragments, Error> {
        Ok(self.draw_view(view)?.0)
    }

    /// `view` as a standalone SVG document with the page stylesheet.
    pub fn render_document(&self, view: &View) -> Result<String, Error> {
        let (fragments, drawing) = self.draw_view(view)?;
        Ok(page::svg_document(&fragments, &drawing.bounds))
    }

    fn draw_view(&self, view: &View) -> Result<(Fragments, Arc<Drawing>), Error> {
        let focus = view.focus.as_ref();
        let config = &self.layout_config;
        let base = self.app.base();
        let mut loaded: BTreeMap<String, Layer> = BTreeMap::new();
        let mut infos: BTreeMap<String, LayerInfo> = BTreeMap::new();
        for info in self.app.layers()? {
            let changes = self.app.diff(&info.name)?;
            loaded.insert(info.name.clone(), Layer { name: info.name.clone(), changes });
            infos.insert(info.name.clone(), info);
        }
        let layers_of = |names: &[String]| -> Result<Vec<Layer>, AppError> {
            names.iter().map(|n| loaded.get(n).cloned().ok_or_else(|| AppError::UnknownLayer(n.clone()))).collect()
        };
        let names: Vec<String> = loaded.keys().cloned().collect();
        let mut compositions: Vec<Vec<String>> = vec![Vec::new()];
        compositions.extend(names.iter().map(|name| vec![name.clone()]));
        if names.len() > 1 {
            compositions.push(names);
        }
        let view_world = World::compose(&base, &layers_of(&view.layers)?);
        // Fails first for a view that cannot render: an unknown layer (above) or focus.
        if let Some(focus) = focus.filter(|f| !view_world.nodes.contains_key(*f)) {
            return Err(CoreError::UnknownNode(focus.clone()).into());
        }
        let view_scene = scene(&view_world, focus, config.max_depth);
        let narrations: Vec<NarrationView> =
            view.layers.iter().map(|name| self.app.narration(name)).collect::<Result<_, AppError>>()?;
        let narrated: Vec<LayerNarration> = view
            .layers
            .iter()
            .zip(&narrations)
            .map(|(name, narration)| LayerNarration { name, view: narration })
            .collect();
        let mut tree = LayoutTree::default();
        // The sidebar reads each layer in a world of its own; these are those worlds.
        let mut layer_worlds: BTreeMap<String, World> = BTreeMap::new();
        for layers in compositions {
            let world = World::compose(&base, &layers_of(&layers)?);
            scene(&world, focus, config.max_depth).extend_tree(&world, &mut tree, config);
            if let [only] = layers.as_slice() {
                layer_worlds.insert(only.clone(), world);
            }
        }
        view_scene.extend_tree(&view_world, &mut tree, config);
        let drawing = {
            // A panic inside `drawing` happens before it replaces a cache entry, so the cache is whole.
            let mut layout = self.layout.lock().unwrap_or_else(PoisonError::into_inner);
            layout.drawing(focus, tree)?
        };

        let colours = self.area_colours.borrow().clone();
        let marks = self.worktree_marks.borrow().clone();
        let mut levels: Vec<Option<Id>> = focus.map(|f| view_world_ancestors(&view_world, f)).unwrap_or_default();
        levels.extend(
            view_scene.members.iter().filter(|(_, m)| m.role == Role::Container).map(|(k, _)| Some(k.id.clone())),
        );
        let mut shown = vec![focus.cloned()];
        shown.extend(levels);
        let shown: Vec<Option<&Id>> = shown.iter().map(Option::as_ref).collect();
        let diagrams = self.app.diagrams(&shown, &view.layers, view.rules)?;
        let badges = badge_notes(&view_scene, &view_world, &narrated);
        let banner = banner_html(&narrated);
        // The change is mapped onto this view's own diagram, so only the shown layers' nodes are touched.
        let impact = self.impact_state();
        let report = impact.report_for(&view_world.nodes);
        let impacted = touches(report.as_ref(), &view_world.nodes);
        let code = files_by_node(report.as_ref());
        let summaries = impact.commits().map(|pair| self.app.change_summaries(pair)).unwrap_or_default();
        let overlays = Overlays {
            selected: view.selected.as_ref(),
            badges: &badges,
            impacted: &impacted,
            code: &code,
            summaries: &summaries,
        };
        let mut fragments = render(&view_scene, &drawing, &diagrams, focus, overlays, config, &colours)?;
        let rules = if !view.rules {
            RulesState::Off
        } else if !self.app.rules_loaded() {
            RulesState::NoneLoaded
        } else {
            RulesState::Loaded
        };
        // Skipped when rules are off or the base has none, so the sidebar can say which of those it
        // is rather than show a zero.
        let introduced = match rules {
            RulesState::Loaded => self.app.introduced_violations(&view.layers)?,
            RulesState::Off | RulesState::NoneLoaded => vec![Vec::new(); view.layers.len()],
        };
        let active: Vec<LayerInput> = view
            .layers
            .iter()
            .zip(introduced.into_iter().zip(narrations))
            .map(|(name, (violations, narration))| {
                let unknown = || AppError::UnknownLayer(name.clone());
                let info = infos.get(name).ok_or_else(unknown)?.clone();
                Ok(LayerInput {
                    suggested: self.suggested_branches(&info),
                    info,
                    layer: loaded.get(name).ok_or_else(unknown)?.clone(),
                    world: layer_worlds.remove(name).ok_or_else(unknown)?,
                    rules,
                    violations,
                    mark: marks.get(name).cloned(),
                    narration,
                })
            })
            .collect::<Result<_, Error>>()?;
        let inputs = SidebarInputs {
            base: &base,
            view_world: &view_world,
            layers: active,
            branches_route: self.base.url(BRANCHES_ROUTE),
            promote_route: self.base.url(PROMOTE_ROUTE),
            push_route: self.base.url(PUSH_ROUTE),
            max_depth: config.max_depth,
            row_limit: view.sidebar_limit,
        };
        fragments.sidebar = sidebar_html(&sidebar_view(&inputs));
        fragments.banner = banner;
        fragments.impact = results_html(&impact, report.as_ref(), &summaries, &view_world, focus, config.max_depth);
        Ok((fragments, drawing))
    }

    /// `render_view` on a blocking thread: the app is synchronous and diagrams scale with the model.
    pub(crate) async fn render_view_blocking(&self, view: &View) -> Result<Fragments, Error> {
        let (state, view) = (self.clone(), view.clone());
        tokio::task::spawn_blocking(move || state.render_view(&view)).await.map_err(Error::RenderTask)?
    }

    /// `requested` without the layers that are not loaded and without repeats, in its order.
    pub(crate) fn known_layers(&self, requested: &[String]) -> Result<Vec<String>, AppError> {
        let known: Vec<String> = self.app.layers()?.into_iter().map(|layer| layer.name).collect();
        let mut kept: Vec<String> = Vec::new();
        for name in requested {
            if known.contains(name) && !kept.contains(name) {
                kept.push(name.clone());
            }
        }
        Ok(kept)
    }

    /// The view a page URL names, made one that renders the way a stream reset would: unknown and
    /// repeated layers are dropped, and a focus that is not a node of the composed model falls back
    /// to the top level. The page then rewrites its URL to what it actually shows, so a stale link
    /// lands somewhere sensible instead of on an error.
    pub fn initial_view(
        &self,
        focus: Option<&str>,
        requested: &[String],
        select: Option<&str>,
    ) -> Result<page::Initial, Error> {
        let layers = self.known_layers(requested)?;
        let selected = select.and_then(|raw| Id::new(raw).ok()).map(|id| Ref::Node(id).to_string()).unwrap_or_default();
        let Some(focus) = focus.and_then(|raw| Id::new(raw).ok()) else {
            return Ok(page::Initial { layers, selected, ..page::Initial::default() });
        };
        let named: Vec<Layer> = layers
            .iter()
            .map(|name| Ok(Layer { name: name.clone(), changes: self.app.diff(name)? }))
            .collect::<Result<_, AppError>>()?;
        let world = World::compose(&self.app.base(), &named);
        if !world.nodes.contains_key(&focus) {
            return Ok(page::Initial { layers, selected, ..page::Initial::default() });
        }
        let trail = view_world_ancestors(&world, &focus)
            .into_iter()
            .rev()
            .map(|level| level.map(|id| id.as_str().to_owned()).unwrap_or_default())
            .collect();
        Ok(page::Initial { focus: focus.as_str().to_owned(), layers, selected, trail })
    }

    /// Where the element `raw` is shown now: its entry among the decisions when it is a decision
    /// record, else the level of the diagram its box is on, with the box picked out and the layer
    /// on that has it. `layer` is the one to prefer. The diagram's top for what no longer exists.
    fn locate(&self, raw: &str, layer: Option<&str>) -> Result<String, Error> {
        let found = match Id::new(raw) {
            Ok(id) => self.app.locate_node(&id, layer)?,
            Err(_) => None,
        };
        let Some(found) = found else {
            return Ok(self.base().url("/"));
        };
        if found.node.kind.as_str() == cel_core::ADR_KIND {
            return Ok(adr_page::adr_href(self.base(), &found.node.id));
        }
        let level = found.node.parent_id.as_ref().map_or_else(
            || "/".to_owned(),
            |parent| format!("{}{}", page::NODE_ROUTE, plan_page::percent_encode(parent.as_str())),
        );
        let layer = found
            .layer
            .map_or_else(String::new, |layer| format!("{}={}&", page::LAYER_PARAM, plan_page::percent_encode(&layer)));
        let select = plan_page::percent_encode(found.node.id.as_str());
        Ok(self.base().url(&format!("{level}?{layer}{}={select}", page::SELECT_PARAM)))
    }

    pub(crate) fn layers_panel(&self) -> Result<String, AppError> {
        let marks = self.worktree_marks.borrow().clone();
        Ok(page::layers_panel(&self.app.layers()?, &marks))
    }

    /// The plan `name` with what its page shows around it, read on a blocking thread.
    pub(crate) async fn plan_view(&self, name: String) -> Result<plan_page::PlanView, Error> {
        let app = self.app.clone();
        let view = tokio::task::spawn_blocking(move || {
            let plan = app.get_plan(&name)?;
            let mut nesting = plan_page::Nesting::of(&name, app.list_plans()?);
            if plan.nodes.iter().any(|node| !node.adrs.is_empty()) {
                let titled = app.decisions()?.records.into_iter().map(|(id, held)| (id, held.adr.title));
                nesting.adr_titles = titled.collect();
            }
            let chat = ChatView { references: app.chat_references(&name)?, agent: app.agent_presence(&name) };
            Ok::<_, AppError>(plan_page::PlanView { plan, nesting, chat })
        })
        .await
        .map_err(Error::RenderTask)??;
        Ok(view)
    }

    /// Every release with the plans that are not in one, read on a blocking thread.
    pub(crate) async fn release_board(&self) -> Result<(Vec<ReleaseView>, Vec<cel_app::PlanSummary>), Error> {
        let app = self.app.clone();
        let board = tokio::task::spawn_blocking(move || Ok::<_, AppError>((app.list_releases()?, app.list_plans()?)))
            .await
            .map_err(Error::RenderTask)??;
        Ok(board)
    }

    /// The release `name` and which of its plans have work under way, read on a blocking thread;
    /// `UnknownRelease` when there is none.
    pub(crate) async fn release_view(&self, name: String) -> Result<(ReleaseView, BTreeSet<String>), Error> {
        let app = self.app.clone();
        let view = tokio::task::spawn_blocking(move || {
            let view = app.get_release(&name)?;
            let mut started = BTreeSet::new();
            for summary in &view.plans {
                let plan = app.get_plan(&summary.name)?;
                if plan.nodes.iter().any(|n| n.kind == PlanNodeKind::Task && n.status != PlanStatus::Proposed) {
                    started.insert(summary.name.clone());
                }
            }
            Ok::<_, AppError>((view, started))
        })
        .await
        .map_err(Error::RenderTask)??;
        Ok(view)
    }

    pub(crate) fn stream_queue(&self) -> usize {
        self.stream.queue
    }
}

/// The server's routes. Returns a plain `Router` so a binary can merge or nest more services
/// (`.nest_service("/mcp", ...)`) before serving it.
pub fn router(state: ServerState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/node/{focus}", get(node_index))
        .route("/open/{id}", get(open_node))
        .route("/plans", get(plans_index))
        .route("/plans/stream", get(plans_index_stream))
        .route("/plans/{name}", get(plan_index))
        .route("/plans/{name}/messages", post(plan_message))
        .route("/plans/{name}/nodes/{node}/decide/{option}", post(plan_decide))
        .route(ADRS_ROUTE, get(adrs_index))
        .route(ADR_ROWS_ROUTE, get(adr_rows))
        .route("/adrs/{id}", get(adr_index))
        .route(RULES_ROUTE, get(rules_index))
        .route(RULE_ROWS_ROUTE, get(rule_rows))
        .route("/rules/{name}", get(rule_index))
        .route(NEW_RULE_ROUTE, get(new_rule))
        .route(RULE_PREVIEW_ROUTE, post(rule_preview))
        .route(RULE_SAVE_ROUTE, post(rule_save))
        .route(CONFLICTS_ROUTE, get(conflicts_index))
        .route(SETTLE_ROUTE, post(conflict_settle))
        .route("/releases", get(releases_board))
        .route("/releases/stream", get(releases_stream))
        .route("/releases/{name}", get(release_index))
        .route("/releases/{name}/stream", get(release_stream))
        .route("/releases/{name}/ship", post(release_ship))
        .route("/plans/{name}/stream", get(plan_stream))
        .route("/datastar.js", get(datastar_js))
        .route("/stream", get(stream_handler))
        .route("/healthz", get(healthz))
        .route("/ready", get(ready))
        .route(BRANCHES_ROUTE, post(branch_link).delete(branch_unlink))
        .route(PROMOTE_ROUTE, post(layer_promote))
        .route(PUSH_ROUTE, post(layer_push))
        .route("/impact", get(impact_state).post(impact_request).delete(impact_clear))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .with_state(state)
}

/// Liveness: the process answers requests.
pub(crate) async fn healthz() -> Json<Value> {
    Json(json!({"status": "ok"}))
}

/// Readiness: 200 while the server takes traffic. The model is loaded and the port bound before
/// the router exists, so a probe that finds the port closed already knows the server is not ready;
/// once shutdown begins this answers 503 so a load balancer stops sending requests while streams
/// drain.
async fn ready(State(state): State<ServerState>) -> Response {
    if state.shutdown().is_cancelled() {
        return envelope(StatusCode::SERVICE_UNAVAILABLE, "shutting_down", "the server is shutting down");
    }
    Json(json!({"status": "ready"})).into_response()
}

async fn not_found() -> Response {
    envelope(StatusCode::NOT_FOUND, "not_found", "no such route")
}

async fn method_not_allowed() -> Response {
    envelope(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "method not allowed for this route")
}

/// The page at the top level: `/`, with one `layer` query parameter per active layer.
async fn index(
    State(state): State<ServerState>,
    query: Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> Result<Html<String>, Error> {
    page_response(&state, None, query).await
}

/// The page drilled into one node: `/node/<id>`, with the same `layer` parameters as `/`.
async fn node_index(
    State(state): State<ServerState>,
    Path(focus): Path<String>,
    query: Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> Result<Html<String>, Error> {
    page_response(&state, Some(focus), query).await
}

#[derive(Deserialize)]
struct OpenQuery {
    layer: Option<String>,
}

/// Leads to a diagram element. A link holds only the id, so it still works after the element's
/// layer is merged or its box is moved.
async fn open_node(
    State(state): State<ServerState>,
    Path(id): Path<String>,
    query: Result<Query<OpenQuery>, QueryRejection>,
) -> Result<Redirect, Error> {
    let Query(query) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    let target = tokio::task::spawn_blocking(move || state.locate(&id, query.layer.as_deref()))
        .await
        .map_err(Error::RenderTask)??;
    Ok(Redirect::to(&target))
}

async fn page_response(
    state: &ServerState,
    focus: Option<String>,
    query: Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> Result<Html<String>, Error> {
    let Query(pairs) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    let select = pairs.iter().find(|(k, _)| k == page::SELECT_PARAM).map(|(_, v)| v.clone());
    let layers: Vec<String> = pairs.into_iter().filter(|(k, _)| k == page::LAYER_PARAM).map(|(_, v)| v).collect();
    let worker = state.clone();
    let initial =
        tokio::task::spawn_blocking(move || worker.initial_view(focus.as_deref(), &layers, select.as_deref()))
            .await
            .map_err(Error::RenderTask)??;
    let marks = state.worktree_marks.borrow().clone();
    Ok(Html(page::page(
        state.base(),
        &state.app.layers()?,
        &marks,
        state.store_badge().as_ref(),
        &state.app.codebases(),
        &initial,
    )))
}

#[derive(Deserialize, Default)]
struct IndexQuery {
    #[serde(default)]
    show: plan_page::PlanFilter,
}

impl ServerState {
    pub(crate) async fn plan_summaries(&self) -> Result<Vec<cel_app::PlanSummary>, Error> {
        let app = self.app.clone();
        Ok(tokio::task::spawn_blocking(move || app.list_plans()).await.map_err(Error::RenderTask)??)
    }
}

#[derive(Deserialize, Default)]
struct SearchQuery {
    #[serde(default)]
    q: String,
}

async fn decisions(state: &ServerState) -> Result<Decisions, Error> {
    let app = state.app.clone();
    Ok(tokio::task::spawn_blocking(move || app.decisions()).await.map_err(Error::RenderTask)??)
}

/// The table of decision records, narrowed to a search.
async fn adrs_index(
    State(state): State<ServerState>,
    query: Result<Query<SearchQuery>, QueryRejection>,
) -> Result<Html<String>, Error> {
    let Query(query) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    Ok(Html(adr_page::page(state.base(), &decisions(&state).await?, &query.q)))
}

/// Only the table, for the search box to swap in while the person types.
async fn adr_rows(
    State(state): State<ServerState>,
    query: Result<Query<SearchQuery>, QueryRejection>,
) -> Result<Html<String>, Error> {
    let Query(query) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    Ok(Html(adr_page::table(state.base(), &decisions(&state).await?, &query.q)))
}

/// One decision record with the records before, after and beside it.
async fn adr_index(State(state): State<ServerState>, Path(raw): Path<String>) -> Result<Html<String>, Error> {
    let id = Id::new(&raw)?;
    let decisions = decisions(&state).await?;
    let html = adr_page::record_page(state.base(), &decisions, &id).ok_or(CoreError::UnknownAdr(id))?;
    Ok(Html(html))
}

async fn all_rules(state: &ServerState) -> Result<Vec<RuleView>, Error> {
    let app = state.app.clone();
    Ok(tokio::task::spawn_blocking(move || app.rules()).await.map_err(Error::RenderTask)??)
}

/// The table of architecture rules, narrowed to a search.
async fn rules_index(
    State(state): State<ServerState>,
    query: Result<Query<SearchQuery>, QueryRejection>,
) -> Result<Html<String>, Error> {
    let Query(query) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    Ok(Html(rules_page::page(state.base(), &all_rules(&state).await?, &query.q, state.app.owns_model())))
}

/// Only the table, for the search box to swap in while the person types.
async fn rule_rows(
    State(state): State<ServerState>,
    query: Result<Query<SearchQuery>, QueryRejection>,
) -> Result<Html<String>, Error> {
    let Query(query) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    Ok(Html(rules_page::table(state.base(), &all_rules(&state).await?, &query.q)))
}

/// One rule with what it flags, and the form to change it.
async fn rule_index(State(state): State<ServerState>, Path(raw): Path<String>) -> Result<Html<String>, Error> {
    let name = RuleName::new(raw)?;
    let app = state.app.clone();
    let view = tokio::task::spawn_blocking(move || app.rule(&name)).await.map_err(Error::RenderTask)??;
    Ok(Html(rules_page::rule_page(state.base(), &state.app.base(), view, state.app.owns_model())))
}

async fn new_rule(State(state): State<ServerState>) -> Html<String> {
    Html(rules_page::new_page(state.base(), &state.app.base(), state.app.owns_model()))
}

async fn rule_preview(
    state: State<ServerState>,
    headers: HeaderMap,
    body: RuleFormBody,
) -> Result<Html<String>, Error> {
    edit_rule(state, &headers, body, false).await
}

async fn rule_save(state: State<ServerState>, headers: HeaderMap, body: RuleFormBody) -> Result<Html<String>, Error> {
    edit_rule(state, &headers, body, true).await
}

type RuleFormBody = Result<Form<Vec<(String, String)>>, FormRejection>;

/// Another site's page can post a form here but not set the header the page's own library adds, so
/// requiring it keeps those out.
pub(crate) fn require_page_request(headers: &HeaderMap) -> Result<(), Error> {
    if headers.contains_key(PAGE_REQUEST_HEADER) {
        return Ok(());
    }
    Err(Error::BadSignals(format!("the {PAGE_REQUEST_HEADER} header is missing")))
}

/// Answers with the form and what came of it, refusals included.
async fn edit_rule(
    State(state): State<ServerState>,
    headers: &HeaderMap,
    body: RuleFormBody,
    save: bool,
) -> Result<Html<String>, Error> {
    require_page_request(headers)?;
    let Form(fields) = body.map_err(|e| Error::BadSignals(e.to_string()))?;
    let html = move || {
        let form = RuleForm::new(fields);
        let outcome = rule_outcome(&state.app, &form, save);
        rules_page::editor(state.base(), &state.app.base(), &form, &outcome)
    };
    Ok(Html(tokio::task::spawn_blocking(html).await.map_err(Error::RenderTask)?))
}

fn rule_outcome(app: &LiveApp, form: &RuleForm, save: bool) -> Outcome {
    let refused = |error: AppError| {
        let error = Error::from(error);
        if error.status_and_code().0.is_server_error() {
            tracing::error!(error = %error, "an architecture rule could not be checked or saved");
        }
        Outcome::Refused(error.for_viewers())
    };
    let new = match form.rule() {
        Ok(new) => new,
        Err(problem) => return Outcome::Refused(problem),
    };
    if form.is_new() && app.rule(&new.name).is_ok() {
        return Outcome::Refused(format!("There is already a rule named {}. Open that one to change it.", new.name));
    }
    match app.preview_rule(new.clone()) {
        Ok(view) if save && form.was_previewed(&view.rule) => app.save_rule(new).map_or_else(refused, Outcome::Saved),
        Ok(view) if save => Outcome::PreviewedAgain(view),
        Ok(view) => Outcome::Previewed(view),
        Err(error) => refused(error),
    }
}

/// What this store and its remote changed differently.
async fn conflicts_index(State(state): State<ServerState>) -> Result<Html<String>, Error> {
    let open = state.open_conflicts().await?;
    Ok(Html(conflicts_page::page(state.base(), open.as_deref())))
}

/// Whose version of a conflict to keep.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum KeepParam {
    Ours,
    Theirs,
}

impl From<KeepParam> for Keep {
    fn from(keep: KeepParam) -> Self {
        match keep {
            KeepParam::Ours => Self::Ours,
            KeepParam::Theirs => Self::Theirs,
        }
    }
}

#[derive(Deserialize)]
struct SettleQuery {
    branch: String,
    target: String,
    keep: KeepParam,
    /// The remote's model the page showed; absent when the remote had none.
    seen: Option<String>,
}

/// The person choosing a version of one conflict. The list is patched either way, with the reason
/// when the choice could not be made. The JSON body goes unread: requiring it keeps other sites'
/// forms from posting here.
async fn conflict_settle(
    State(state): State<ServerState>,
    query: Result<Query<SettleQuery>, QueryRejection>,
    body: Result<Json<serde::de::IgnoredAny>, JsonRejection>,
) -> Result<Response, Error> {
    let Json(serde::de::IgnoredAny) = body.map_err(|e| Error::BadSignals(e.to_string()))?;
    let Query(query) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    let bad = |e: AppError| Error::BadSignals(e.to_string());
    let branch = BranchName::new(&query.branch).map_err(bad)?;
    let target: ConflictTarget = query.target.parse().map_err(bad)?;
    let seen = query.seen.map(|seen| seen.parse::<ContentId>()).transpose().map_err(bad)?;
    let notice = state.settle_conflict(branch, target, query.keep.into(), seen).await.err().map(|refused| {
        if refused.status_and_code().0.is_server_error() {
            tracing::error!(error = %refused, "a conflict could not be settled");
        }
        refused.for_viewers()
    });
    let open = state.open_conflicts().await?;
    let html = conflicts_page::fragment(state.base(), open.as_deref(), notice.as_deref());
    let event = datastar::prelude::PatchElements::new(html).write_as_axum_sse_event();
    Ok(Sse::new(tokio_stream::iter([Ok::<_, Infallible>(event)])).into_response())
}

/// The list of plans with their progress, the questions waiting on the person first.
async fn plans_index(
    State(state): State<ServerState>,
    query: Result<Query<IndexQuery>, QueryRejection>,
) -> Result<Html<String>, Error> {
    let Query(query) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    Ok(Html(plan_page::plans_index_page(state.base(), &state.plan_summaries().await?, query.show)))
}

/// The follow-up of the plans list: it redraws each time any plan changes.
async fn plans_index_stream(
    State(state): State<ServerState>,
    query: Result<Query<IndexQuery>, QueryRejection>,
) -> Result<Response, Error> {
    let Query(query) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    // Subscribe before the first render so no event between the two is missed.
    let events = state.app.subscribe();
    let first = plan_page::plans_index_fragment(state.base(), &state.plan_summaries().await?, query.show);
    let (tx, rx) = mpsc::channel::<Event>(state.stream_queue());
    let keep_alive = KeepAlive::new().interval(state.stream.keep_alive);
    tokio::spawn(stream::run_plans_index(state, query.show, events, first, tx));
    Ok(Sse::new(ReceiverStream::new(rx).map(Ok::<_, Infallible>)).keep_alive(keep_alive).into_response())
}

#[derive(Deserialize, Default)]
struct BoardQuery {
    #[serde(default)]
    show: release_page::ReleaseFilter,
}

/// The release board: in-flight releases with a roadmap strip of their plans.
async fn releases_board(
    State(state): State<ServerState>,
    query: Result<Query<BoardQuery>, QueryRejection>,
) -> Result<Html<String>, Error> {
    let Query(query) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    let (views, plans) = state.release_board().await?;
    Ok(Html(release_page::board_page(state.base(), &views, &plans, query.show)))
}

/// The follow-up of the board: it redraws each time a plan or a release changes.
async fn releases_stream(
    State(state): State<ServerState>,
    query: Result<Query<BoardQuery>, QueryRejection>,
) -> Result<Response, Error> {
    let Query(query) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    // Subscribe before the first render so no event between the two is missed.
    let events = state.app.subscribe();
    let (views, plans) = state.release_board().await?;
    let first = release_page::board_fragment(state.base(), &views, &plans, query.show);
    let (tx, rx) = mpsc::channel::<Event>(state.stream_queue());
    let keep_alive = KeepAlive::new().interval(state.stream.keep_alive);
    tokio::spawn(stream::run_board(state, query.show, events, first, tx));
    Ok(Sse::new(ReceiverStream::new(rx).map(Ok::<_, Infallible>)).keep_alive(keep_alive).into_response())
}

async fn release_index(State(state): State<ServerState>, Path(name): Path<String>) -> Result<Html<String>, Error> {
    let (view, started) = state.release_view(name).await?;
    Ok(Html(release_page::release_page(state.base(), &view, &started)))
}

/// The follow-up of a release page: its graph now, then again each time a plan or a release changes.
async fn release_stream(State(state): State<ServerState>, Path(name): Path<String>) -> Result<Response, Error> {
    let events = state.app.subscribe();
    let (view, started) = state.release_view(name.clone()).await?;
    let first = release_page::release_fragment(state.base(), &view, &started);
    let (tx, rx) = mpsc::channel::<Event>(state.stream_queue());
    let keep_alive = KeepAlive::new().interval(state.stream.keep_alive);
    tokio::spawn(stream::run_release(state, name, events, first, tx));
    Ok(Sse::new(ReceiverStream::new(rx).map(Ok::<_, Infallible>)).keep_alive(keep_alive).into_response())
}

#[derive(Deserialize)]
struct BranchQuery {
    layer: String,
    codebase: String,
    branch: String,
}

/// The person confirming that a branch holds code of the layer; every open page shows it through
/// its stream.
async fn branch_link(
    State(state): State<ServerState>,
    query: Result<Query<BranchQuery>, QueryRejection>,
) -> Result<Response, Error> {
    let Query(BranchQuery { layer, codebase, branch }) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    tokio::task::spawn_blocking(move || {
        let code = state.code.as_ref().ok_or(Error::NoRepository)?;
        let branch = code.code_of(&state.app.codebases(), Some(&codebase))?.branch(&branch)?;
        Ok::<_, Error>(state.app.link_branch(&layer, branch)?)
    })
    .await
    .map_err(Error::RenderTask)??;
    Ok(no_events())
}

async fn branch_unlink(
    State(state): State<ServerState>,
    query: Result<Query<BranchQuery>, QueryRejection>,
) -> Result<Response, Error> {
    let Query(BranchQuery { layer, codebase, branch }) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    tokio::task::spawn_blocking(move || state.app.unlink_branch(&layer, &codebase, &branch))
        .await
        .map_err(Error::RenderTask)??;
    Ok(no_events())
}

#[derive(Deserialize)]
struct LayerQuery {
    layer: String,
}

/// The person folding a drafted layer into the model; every open page follows through its stream.
/// A refusal is shown in the page that asked. The JSON body goes unread: requiring it keeps other
/// sites' forms from posting here.
async fn layer_promote(
    State(state): State<ServerState>,
    query: Result<Query<LayerQuery>, QueryRejection>,
    body: Result<Json<serde::de::IgnoredAny>, JsonRejection>,
) -> Result<Response, Error> {
    let Json(serde::de::IgnoredAny) = body.map_err(|e| Error::BadSignals(e.to_string()))?;
    let Query(LayerQuery { layer }) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    let done = tokio::task::spawn_blocking(move || state.app.promote(&layer)).await.map_err(Error::RenderTask)?;
    Ok(answer_page(done.map(drop)))
}

/// The person sending a drafted layer to the project's repository. Like `layer_promote`.
async fn layer_push(
    State(state): State<ServerState>,
    query: Result<Query<LayerQuery>, QueryRejection>,
    body: Result<Json<serde::de::IgnoredAny>, JsonRejection>,
) -> Result<Response, Error> {
    let Json(serde::de::IgnoredAny) = body.map_err(|e| Error::BadSignals(e.to_string()))?;
    let Query(LayerQuery { layer }) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    let done = tokio::task::spawn_blocking(move || state.app.push_layer(&layer)).await.map_err(Error::RenderTask)?;
    Ok(answer_page(done.map(drop)))
}

/// Nothing when the layer was changed, and a message in the page that asked when that was refused.
fn answer_page(done: Result<(), AppError>) -> Response {
    let Err(refused) = done.map_err(Error::from) else {
        return no_events();
    };
    if refused.status_and_code().0.is_server_error() {
        tracing::error!(error = %refused, "a layer could not be merged or pushed");
    }
    // The text can hold model content, which must not end the script element it travels in.
    let text = Value::String(refused.for_viewers()).to_string().replace('<', "\\u003c");
    let script = format!("alert({text})");
    let event = datastar::prelude::ExecuteScript::new(script).write_as_axum_sse_event();
    Sse::new(tokio_stream::iter([Ok::<_, Infallible>(event)])).into_response()
}

/// The person's sign-off. Refused unless the release is ready; every open page of it follows the
/// change through its stream.
async fn release_ship(State(state): State<ServerState>, Path(name): Path<String>) -> Result<Response, Error> {
    let app = state.app.clone();
    tokio::task::spawn_blocking(move || app.ship_release(&name)).await.map_err(Error::RenderTask)??;
    Ok(no_events())
}

/// What the plan page's chat box sends.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChatSignals {
    chat_text: String,
    /// The step the message is about; empty for none.
    #[serde(default)]
    chat_node: String,
    /// The message it answers; 0 for none, and absent from a client that does not say.
    chat_reply: Option<u64>,
}

impl ChatSignals {
    fn topic(&self) -> Result<Topic, Error> {
        Ok(match (self.chat_reply, self.chat_node.as_str()) {
            (Some(id), _) if id > 0 => Topic::Message(id),
            (Some(_), "") => Topic::General,
            (None, "") => Topic::Unstated,
            (_, raw) => Topic::Step(cel_core::PlanNodeId::new(raw).map_err(|e| Error::BadSignals(e.to_string()))?),
        })
    }
}

/// The person writing to the agent: the message joins the plan's chat, and every open page of the
/// plan shows it through its stream.
async fn plan_message(
    State(state): State<ServerState>,
    Path(name): Path<String>,
    body: Result<Json<ChatSignals>, JsonRejection>,
) -> Result<Response, Error> {
    let Json(signals) = body.map_err(|e| Error::BadSignals(e.to_string()))?;
    let message = NewMessage::new(Author::User, signals.topic()?, signals.chat_text);
    let app = state.app.clone();
    let plan = tokio::task::spawn_blocking(move || app.post_plan_message(&name, &message))
        .await
        .map_err(Error::RenderTask)??;
    Ok(chat_sent(&plan))
}

/// The person picking an option of a decision: it is taken, and the agent finds a chat line saying
/// so. Every open page of the plan redraws through its stream, so the reply carries no patch.
async fn plan_decide(
    State(state): State<ServerState>,
    Path((name, node, option)): Path<(String, String, String)>,
) -> Result<Response, Error> {
    let parse = |raw: &str| cel_core::PlanNodeId::new(raw).map_err(|e| Error::BadSignals(e.to_string()));
    let (node, option) = (parse(&node)?, parse(&option)?);
    let app = state.app.clone();
    tokio::task::spawn_blocking(move || app.decide_plan(&name, &node, &option)).await.map_err(Error::RenderTask)??;
    Ok(no_events())
}

/// Tells the page its message is stored. The page does not empty the box itself: that would race
/// the request, which reads the box when it is sent.
fn chat_sent(plan: &cel_core::Plan) -> Response {
    let signals = chat_panel::sent_signals(plan);
    let event = datastar::prelude::PatchSignals::new(signals.to_string()).write_as_axum_sse_event();
    Sse::new(tokio_stream::iter([Ok::<_, Infallible>(event)])).into_response()
}

#[derive(Deserialize)]
struct PlanQuery {
    step: Option<String>,
}

async fn plan_index(
    State(state): State<ServerState>,
    Path(name): Path<String>,
    query: Result<Query<PlanQuery>, QueryRejection>,
) -> Result<Html<String>, Error> {
    let Query(query) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    let view = state.plan_view(name).await?;
    Ok(Html(plan_page::plan_page(state.base(), &view, query.step.as_deref())))
}

/// The follow-up of a plan page: its canvas and chat now, then again each time either changes.
async fn plan_stream(State(state): State<ServerState>, Path(name): Path<String>) -> Result<Response, Error> {
    // Subscribe before the first render so no event between the two is missed.
    let events = state.app.subscribe();
    let first = state.plan_view(name.clone()).await?;
    let (tx, rx) = mpsc::channel::<Event>(state.stream_queue());
    let keep_alive = KeepAlive::new().interval(state.stream.keep_alive);
    let html = plan_page::plan_live(state.base(), &first);
    tokio::spawn(stream::run_plan(state, name, events, html, tx));
    Ok(Sse::new(ReceiverStream::new(rx).map(Ok::<_, Infallible>)).keep_alive(keep_alive).into_response())
}

/// The answer to a page request whose outcome reaches the page through its open streams.
fn no_events() -> Response {
    Sse::new(tokio_stream::empty::<Result<Event, Infallible>>()).into_response()
}

/// The overlay as JSON: `state` is `idle`, `ready` (with the `report`, mapped onto the layers the
/// request named, and those `layers`) or `failed` (with the `message`).
async fn impact_state(State(state): State<ServerState>) -> Result<Json<serde_json::Value>, Error> {
    Ok(Json(match state.impact_state() {
        ImpactState::Idle => json!({"state": "idle"}),
        ImpactState::Ready { change, layers } => {
            // A layer deleted since the request no longer counts; the rest still do.
            let known: Vec<String> = state.app.layers()?.into_iter().map(|l| l.name).collect();
            let layers: Vec<String> = layers.into_iter().filter(|l| known.contains(l)).collect();
            let model = state.app.composed_model(&layers)?;
            let summaries: BTreeMap<String, String> = state
                .app
                .change_summaries(change.commits())
                .into_iter()
                .map(|(id, text)| (format!("node:{id}"), text))
                .collect();
            json!({
                "state": "ready",
                "layers": layers,
                "base_commit": change.commits().0,
                "head_commit": change.commits().1,
                "report": change.report(&model.nodes, &model.nodes),
                "summaries": summaries,
            })
        }
        ImpactState::Failed(message) => json!({"state": "failed", "message": message}),
    }))
}

/// Works out what the change between the revisions the signals name touches and shows it to every
/// viewer. A request that cannot be answered (an unknown revision, a server with no repository) is
/// not an HTTP error: the page asked, so the page's panel says why.
async fn impact_request(
    State(state): State<ServerState>,
    body: Result<Json<ImpactSignals>, JsonRejection>,
) -> Result<Response, Error> {
    let Json(signals) = body.map_err(|e| Error::BadSignals(e.to_string()))?;
    let worker = state.clone();
    let layers = signals.layers.clone();
    let outcome =
        tokio::task::spawn_blocking(move || worker.compute_impact(&signals)).await.map_err(Error::ImpactTask)?;
    state.set_impact(match outcome {
        Ok(change) => ImpactState::Ready { change: Arc::new(change), layers },
        Err(error) => {
            if error.status_and_code().0.is_server_error() {
                tracing::error!(%error, "could not work out the impact of a code change");
            }
            ImpactState::Failed(error.for_viewers())
        }
    });
    Ok(no_events())
}

async fn impact_clear(State(state): State<ServerState>) -> Response {
    state.set_impact(ImpactState::Idle);
    no_events()
}

pub(crate) async fn datastar_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, DATASTAR_CACHE_CONTROL)],
        DATASTAR_JS,
    )
}

fn parse_signals(query: Result<Query<DatastarParam>, QueryRejection>) -> Result<StreamSignals, Error> {
    let Query(param) = query.map_err(|e| Error::BadSignals(e.to_string()))?;
    let Some(raw) = param.datastar else {
        return Ok(StreamSignals::default());
    };
    let parsed: Option<StreamSignals> = serde_json::from_str(&raw).map_err(|e| Error::BadSignals(e.to_string()))?;
    Ok(parsed.unwrap_or_default())
}

/// A one-event stream that resets the page's view to something that renders.
fn reset_response(state: &ServerState, requested_layers: &[String]) -> Result<Response, Error> {
    let event = stream::view_reset_event(state, requested_layers)?;
    Ok(Sse::new(tokio_stream::once(Ok::<_, Infallible>(event))).into_response())
}

async fn stream_handler(
    State(state): State<ServerState>,
    query: Result<Query<DatastarParam>, QueryRejection>,
) -> Result<Response, Error> {
    let signals = parse_signals(query)?;
    let requested_layers = signals.layers.clone();
    let view = match View::try_from(signals) {
        Ok(view) => view,
        Err(error) if error.is_bad_view() => return reset_response(&state, &requested_layers),
        Err(error) => return Err(error),
    };
    // Subscribe before the first render so no event between the two is missed.
    let events = state.app.subscribe();
    let decorations = state.decorations();
    let first = match state.render_view_blocking(&view).await {
        Ok(first) => first,
        Err(error) if error.is_bad_view() => return reset_response(&state, &requested_layers),
        Err(error) => return Err(error),
    };
    let (tx, rx) = mpsc::channel::<Event>(state.stream_queue());
    let keep_alive = KeepAlive::new().interval(state.stream.keep_alive);
    tokio::spawn(stream::run(state, view, events, decorations, first, tx));
    Ok(Sse::new(ReceiverStream::new(rx).map(Ok::<_, Infallible>)).keep_alive(keep_alive).into_response())
}

/// The levels above `focus`: its parent, the parent's parent, ..., and the top level.
fn view_world_ancestors(world: &World, focus: &Id) -> Vec<Option<Id>> {
    let mut levels: Vec<Option<Id>> = world.ancestors(focus).into_iter().map(Some).collect();
    levels.push(None);
    levels
}

#[cfg(test)]
mod tests {
    use cel_app::AppConfig;
    use cel_core::{Edge, Kind, Node, Op};

    use super::*;
    use crate::testing::{app, id, node};

    #[tokio::test]
    async fn test_ready_is_503_once_shutdown_begins() {
        let state = state(app(AppConfig::default()));
        assert_eq!(ready(State(state.clone())).await.status(), StatusCode::OK);
        state.shutdown_token().cancel();
        assert_eq!(ready(State(state)).await.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    fn child(raw: &str, parent: &str, name: &str) -> Node {
        Node { parent_id: Some(id(parent)), name: name.to_owned(), ..node(raw) }
    }

    fn edge(raw: &str, from: &str, to: &str) -> Edge {
        Edge { id: id(raw), from: id(from), to: id(to), kind: Kind::new("calls").expect("kind"), label: String::new() }
    }

    fn state(app: Arc<LiveApp>) -> ServerState {
        ServerState::new(app, LayoutConfig::default(), StreamConfig::default()).expect("state")
    }

    /// The base holds `a`; layer `rel` adds `b` and `c` inside `a`, `d` beside it, and edges.
    fn layered_app() -> Arc<LiveApp> {
        let app = app(AppConfig::default());
        app.create_layer("rel").expect("layer");
        let ops = [
            Op::AddNode { node: child("b", "a", "B") },
            Op::AddNode { node: child("c", "a", "<C & 'q'>") },
            Op::AddNode { node: node("d") },
            Op::AddEdge { edge: edge("e1", "b", "d") },
            Op::AddEdge { edge: edge("e2", "c", "d") },
            Op::AddEdge { edge: edge("e3", "b", "c") },
        ];
        app.apply_ops("rel", &ops).expect("ops");
        app
    }

    /// `layered_app` with rules: services need an area (every node breaks it), and two edge rules
    /// that flag only `c -> d` (one of the two edges drawn as the route `b/c -> d`) and `b -> c`
    /// (an edge inside `a`).
    fn app_with_rules() -> Arc<LiveApp> {
        let app = layered_app();
        let rule = |name: &str, severity: &str, spec: serde_json::Value| {
            let text = json!({"format": 1, "name": name, "engine": "predicate", "severity": severity,
                "message": format!("{name} broken"), "spec": spec})
            .to_string();
            (cel_core::RuleName::new(name).expect("name"), cel_core::RuleDef::from_json("rule", &text).expect("rule"))
        };
        let rules = [
            rule("needs-area", "should", json!({"kind": "service-has-area"})),
            rule("c-to-d", "must", json!({"kind": "edge-filter", "when": [{"src_under": "c", "dst_under": "d"}]})),
            rule("b-to-c", "must", json!({"kind": "edge-filter", "when": [{"src_under": "b", "dst_under": "c"}]})),
        ]
        .into_iter()
        .collect();
        let cel = cel_core::Cel { manifest: None, guide: None, model: app.base(), rules };
        app.set_base_cel(cel).expect("base");
        app
    }

    #[test]
    fn test_initial_view_keeps_what_renders_and_drops_the_rest() {
        let state = state(layered_app());
        let strings = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        let top = |layers: &[&str]| page::Initial {
            focus: String::new(),
            layers: strings(layers),
            selected: String::new(),
            trail: Vec::new(),
        };
        let cases: [(Option<&str>, &[&str], page::Initial); 5] = [
            (None, &["nope", "rel", "rel"], top(&["rel"])),
            (Some("b"), &[], top(&[])),
            (Some("../x"), &["rel"], top(&["rel"])),
            (
                Some("a"),
                &[],
                page::Initial {
                    focus: "a".to_owned(),
                    layers: Vec::new(),
                    selected: String::new(),
                    trail: strings(&[""]),
                },
            ),
            (
                Some("b"),
                &["rel"],
                page::Initial {
                    focus: "b".to_owned(),
                    layers: strings(&["rel"]),
                    selected: String::new(),
                    trail: strings(&["", "a"]),
                },
            ),
        ];
        for (focus, layers, expected) in cases {
            assert_eq!(
                state.initial_view(focus, &strings(layers), None).expect("view"),
                expected,
                "{focus:?} {layers:?}"
            );
        }
    }

    fn view(focus: Option<&str>, layers: &[&str]) -> View {
        View::new(focus.map(id), layers.iter().map(|l| (*l).to_owned()).collect(), true)
    }

    fn all_markup(f: &Fragments) -> String {
        f.group_elements().concat()
    }

    #[test]
    fn test_render_view_has_no_transforms() {
        let state = state(layered_app());
        for v in [view(None, &["rel"]), view(Some("a"), &["rel"]), view(None, &[])] {
            let out = state.render_view(&v).expect("render");
            assert!(!all_markup(&out).contains("transform"), "{v:?}");
        }
    }

    #[test]
    fn test_render_view_aggregates_edges_between_the_same_members() {
        let out = state(layered_app()).render_view(&view(None, &["rel"])).expect("render");
        let edges: Vec<&String> = out.edges.keys().collect();
        assert_eq!(edges, ["e-e1", "e-e3"], "b->d and c->d meet at a's border as one edge; b->c stays inside a");
        let edge = &out.edges["e-e1"];
        assert!(edge.contains("<title>2 edges: calls \u{d7}2 (rel)</title>"), "{edge}");
        assert!(edge.contains(r#"<g class="count">"#) && edge.contains(">2</text>"), "{edge}");
    }

    #[test]
    fn test_render_view_marks_status_on_containers_and_leaves() {
        let out = state(layered_app()).render_view(&view(None, &["rel"])).expect("render");
        let a = &out.containers["n-a"];
        for class in ["container", "status-unchanged", "changed-below", "drill"] {
            assert!(a.contains(class), "{class}: {a}");
        }
        assert!(out.nodes["n-b"].contains("status-added") && out.nodes["n-d"].contains("status-added"));
        assert!(!out.nodes["n-b"].contains("data-focus"), "a leaf without children is not drillable");
    }

    #[test]
    fn test_render_view_marks_violations_on_nodes_containers_and_aggregated_routes() {
        let out = state(app_with_rules()).render_view(&view(None, &["rel"])).expect("render");
        assert!(out.nodes["n-d"].contains("violation-should"), "{}", out.nodes["n-d"]);
        assert!(out.nodes["n-d"].contains("needs-area") && out.nodes["n-d"].contains("[should] needs-area broken"));
        let a = &out.containers["n-a"];
        assert!(a.contains("violation-below") && a.contains("violation-should"), "{a}");
        let route = &out.edges["e-e1"];
        assert!(route.contains("violation-must"), "one flagged member marks the whole route: {route}");
        assert!(route.contains("[must] c-to-d broken") && !route.contains("b-to-c"), "{route}");
    }

    #[test]
    fn test_render_view_keeps_the_status_stroke_and_adds_a_separate_ring() {
        let out = state(app_with_rules()).render_view(&view(None, &["rel"])).expect("render");
        let d = &out.nodes["n-d"];
        assert!(d.contains("status-added") && d.contains("violation-should"), "{d}");
        assert!(d.contains(r#"<rect class="body""#) || d.contains(r#"class="body""#), "{d}");
        assert!(d.contains(r#"<rect class="rule-ring violation-should""#), "{d}");
        assert!(out.edges["e-e1"].contains(r#"<path class="rule-ring violation-must""#), "{}", out.edges["e-e1"]);
        assert!(!d.contains("transform"));
    }

    #[test]
    fn test_render_view_prefixes_aggregated_route_lines_with_the_member_edge() {
        let out = state(app_with_rules()).render_view(&view(None, &["rel"])).expect("render");
        assert!(out.edges["e-e1"].contains("e2: [must] c-to-d broken"), "{}", out.edges["e-e1"]);
    }

    #[test]
    fn test_render_view_escapes_rule_messages_in_tooltips() {
        let app = layered_app();
        let text = json!({"format": 1, "name": "hostile", "engine": "predicate", "severity": "must",
            "message": "<script>&\"'", "spec": {"kind": "edge-filter", "when": [{"src_under": "c", "dst_under": "d"}]}});
        let rule = cel_core::RuleDef::from_json("rule", &text.to_string()).expect("rule");
        let rules = [(cel_core::RuleName::new("hostile").expect("name"), rule)].into_iter().collect();
        app.set_base_cel(cel_core::Cel { manifest: None, guide: None, model: app.base(), rules }).expect("base");
        let out = state(app).render_view(&view(None, &["rel"])).expect("render");
        let route = &out.edges["e-e1"];
        assert!(!route.contains("<script>") && route.contains("&lt;script&gt;&amp;&quot;&#39;"), "{route}");
    }

    #[test]
    fn test_render_view_marks_the_container_of_a_violating_inner_edge() {
        let out = state(app_with_rules()).render_view(&view(Some("a"), &["rel"])).expect("render");
        assert!(out.edges["e-e3"].contains("violation-must"), "{}", out.edges["e-e3"]);
    }

    #[test]
    fn test_render_view_with_the_rules_toggle_off_draws_no_violations() {
        let state = state(app_with_rules());
        let off = View { rules: false, ..view(None, &["rel"]) };
        let markup = all_markup(&state.render_view(&off).expect("render"));
        assert!(!markup.contains("violation") && !markup.contains("broken"), "{markup}");
    }

    #[test]
    fn test_render_view_without_rules_draws_no_violations() {
        let markup = all_markup(&state(layered_app()).render_view(&view(None, &["rel"])).expect("render"));
        assert!(!markup.contains("violation"), "{markup}");
    }

    /// Markup that only SVG can hold: an HTML parse would turn these into unknown elements.
    fn has_svg_markup(patch: &datastar::prelude::PatchElements) -> bool {
        let text = patch.elements.as_deref().unwrap_or_default();
        ["<g ", "<g>", "<rect", "<path", "<style"].iter().any(|tag| text.contains(tag))
    }

    #[test]
    fn test_patches_keep_svg_and_html_namespaces_apart_and_never_touch_the_viewport() {
        let state = state(app_with_rules());
        let on = state.render_view(&view(None, &["rel"])).expect("render");
        let off = state.render_view(&View { rules: false, ..view(None, &["rel"]) }).expect("render");
        let selected =
            state.render_view(&View { selected: Some(Ref::Node(id("d"))), ..view(None, &["rel"]) }).expect("render");
        let empty = state.render_view(&view(None, &[])).expect("render");
        let mut all = crate::stream::patches(&off, &on);
        all.extend(crate::stream::patches(&on, &selected));
        all.extend(crate::stream::patches(&selected, &empty));
        all.extend(crate::stream::snapshot(&selected));
        assert!(all.iter().any(|p| p.elements.as_deref().is_some_and(|e| e.contains(r#"id="sidebar-body""#))));
        for patch in &all {
            let text = format!("{patch:?}");
            assert!(!text.contains("transform"), "{text}");
            assert!(!text.contains(r#"id="viewport""#) && !text.contains("#viewport"), "{text}");
            let is_sidebar = patch.elements.as_deref().is_some_and(|e| e.contains(r#"id="sidebar-body""#));
            if is_sidebar {
                assert_eq!(patch.namespace, datastar::consts::Namespace::Html, "{text}");
                assert!(!has_svg_markup(patch), "{text}");
            } else if has_svg_markup(patch) {
                assert_eq!(patch.namespace, datastar::consts::Namespace::Svg, "{text}");
            }
        }
    }

    #[test]
    fn test_render_view_counts_violations_that_flag_no_element_in_the_header_badge() {
        let app = layered_app();
        let text = json!({"format": 1, "name": "ghost", "engine": "predicate", "severity": "must",
            "message": "ghost", "spec": {"kind": "edge-filter", "when": [{"src_owner": "nobody"}]}});
        let rule = cel_core::RuleDef::from_json("rule", &text.to_string()).expect("rule");
        let rules = [(cel_core::RuleName::new("ghost").expect("name"), rule)].into_iter().collect();
        app.set_base_cel(cel_core::Cel { manifest: None, guide: None, model: app.base(), rules }).expect("base");
        let state = state(app);
        let on = state.render_view(&view(None, &[])).expect("render");
        assert!(on.problems.contains("1 rule problem") && on.problems.contains("rule-unknown-node"), "{}", on.problems);
        let off = state.render_view(&View { rules: false, ..view(None, &[]) }).expect("render");
        assert_eq!(off.problems, r#"<span id="rule-problems"></span>"#);
    }

    #[test]
    fn test_stream_signals_default_to_rules_on() {
        let parsed: StreamSignals = serde_json::from_str(r#"{"layers": ["x"]}"#).expect("signals");
        assert!(View::try_from(parsed).expect("view").rules);
        let off: StreamSignals = serde_json::from_str(r#"{"rules": false}"#).expect("signals");
        assert!(!View::try_from(off).expect("view").rules);
    }

    #[test]
    fn test_render_view_escapes_user_text() {
        let out = state(layered_app()).render_view(&view(None, &["rel"])).expect("render");
        let c = &out.nodes["n-c"];
        assert!(!c.contains("<C") && c.contains("&lt;C &amp; &#39;q&#39;&gt;"), "{c}");
    }

    #[test]
    fn test_render_view_layout_ignores_toggled_layers() {
        let state = state(layered_app());
        let without = state.render_view(&view(None, &[])).expect("render");
        let with = state.render_view(&view(None, &["rel"])).expect("render");
        let box_of = |markup: &str| markup.split("<text").next().map(str::to_owned);
        let a_without = box_of(&without.containers["n-a"]).expect("a");
        let a_with = box_of(&with.containers["n-a"]).expect("a");
        let geometry = |m: &str| m[m.find("<rect").expect("rect")..].to_owned();
        assert_eq!(geometry(&a_without), geometry(&a_with), "a keeps its box while rel adds children to it");
        assert_eq!(without.extent, with.extent);
    }

    #[test]
    fn test_render_view_draws_context_outside_the_frame() {
        let out = state(layered_app()).render_view(&view(Some("a"), &["rel"])).expect("render");
        assert!(out.containers["n-a"].contains("frame"));
        assert!(out.nodes["n-d"].contains("context"));
        assert!(out.edges["e-e1"].contains("context"));
        assert!(out.extent.contains(r#"data-view="a""#));
    }

    #[test]
    fn test_view_from_signals_reads_selection_and_clamps_the_row_limit() {
        use crate::sidebar::SIDEBAR_ROW_HARD_MAX;
        type Expected = Result<(Option<Ref>, usize), ()>;
        let cases: [(&str, Expected); 7] = [
            (r#"{}"#, Ok((None, SIDEBAR_ROW_CAP))),
            (r#"{"selected": ""}"#, Ok((None, SIDEBAR_ROW_CAP))),
            (r#"{"selected": "node:a"}"#, Ok((Some(Ref::Node(id("a"))), SIDEBAR_ROW_CAP))),
            (r#"{"selected": "edge:e1", "sidebarLimit": 800}"#, Ok((Some(Ref::Edge(id("e1"))), 800))),
            (r#"{"sidebarLimit": 0}"#, Ok((None, SIDEBAR_ROW_CAP))),
            (r#"{"sidebarLimit": 4000000000}"#, Ok((None, SIDEBAR_ROW_HARD_MAX))),
            (r#"{"selected": "bogus"}"#, Err(())),
        ];
        for (json, expected) in cases {
            let signals: StreamSignals = serde_json::from_str(json).expect("signals");
            match (View::try_from(signals), expected) {
                (Ok(view), Ok((selected, limit))) => {
                    assert_eq!((view.selected, view.sidebar_limit), (selected, limit), "{json}")
                }
                (Err(error), Err(())) => assert!(error.is_bad_view(), "{json}: {error}"),
                (got, _) => panic!("{json}: {got:?}"),
            }
        }
    }

    #[test]
    fn test_render_view_rings_only_a_selection_the_focus_draws() {
        let state = state(layered_app());
        let select = |focus: Option<&str>, reference: Option<Ref>| {
            let v = View { selected: reference, ..view(focus, &["rel"]) };
            state.render_view(&v).expect("render").selection
        };
        let ring = select(None, Some(Ref::Node(id("d"))));
        assert!(ring.contains(r#"class="selection-ring" data-select="|n-d""#), "{ring}");
        let in_a = select(Some("a"), Some(Ref::Edge(id("e3"))));
        assert!(in_a.contains(r#"data-select="a|e-e3""#), "{in_a}");
        let folded = select(None, Some(Ref::Edge(id("e2"))));
        assert!(folded.contains(r#"data-select="|e-e1""#), "an edge folded into a drawn one is ringed on it: {folded}");
        let bare = r#"<rect id="selection"/>"#;
        assert_eq!(select(None, None), bare);
        assert_eq!(select(None, Some(Ref::Node(id("ghost")))), bare, "not in the model");
        let context = select(Some("a"), Some(Ref::Node(id("d"))));
        assert!(context.contains(r#"data-select="a|n-d""#), "context nodes are ringed too: {context}");
    }

    #[test]
    fn test_sidebar_lists_only_the_violations_a_layer_introduces() {
        let state = state(app_with_rules());
        let html = state.render_view(&view(None, &["rel"])).expect("render").sidebar;
        assert!(html.contains("violation-must") && html.contains("c-to-d broken"), "{html}");
        assert!(
            html.contains("node:b") && !html.contains("node:a&quot;"),
            "a violates needs-area in the base already: {html}"
        );
        let off = state.render_view(&View { rules: false, ..view(None, &["rel"]) }).expect("render").sidebar;
        assert!(off.contains("rules off") && !off.contains("violation-must"), "{off}");
        let none = self::state(layered_app()).render_view(&view(None, &["rel"])).expect("render").sidebar;
        assert!(none.contains("no rules loaded") && !none.contains("0 violations"), "{none}");
    }
}
