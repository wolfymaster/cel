use cel_app::Error as AppError;
use cel_core::Error as CoreError;
use serde_json::{Value, json};

/// A refusal the agent can act on: a stable `code` to branch on and a human-readable `message`.
/// It travels as a tool result with `is_error` set, never as a protocol error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolError {
    pub code: &'static str,
    pub message: String,
}

pub const CODE_NO_ACTIVE_LAYER: &str = "no_active_layer";
pub const CODE_NO_REPOSITORY: &str = "no_repository";
pub const CODE_INTERNAL: &str = "internal";

/// What the agent sees for a failure that is the server's problem. The detail goes to the log:
/// it can carry paths, git stderr or store internals.
const INTERNAL_MESSAGE: &str = "internal error; the server logged the details";

impl ToolError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    pub fn no_active_layer() -> Self {
        Self::new(CODE_NO_ACTIVE_LAYER, "no active layer: call create_layer or select_layer first")
    }

    /// The generic refusal for a failure that is the server's problem.
    pub fn internal() -> Self {
        Self::new(CODE_INTERNAL, INTERNAL_MESSAGE)
    }

    pub fn no_repository() -> Self {
        Self::new(CODE_NO_REPOSITORY, "this server has no git repository to compare revisions in")
    }

    /// The single error envelope: `{"error": {"code": "...", "message": "..."}}`.
    pub fn envelope(&self) -> Value {
        json!({ "error": { "code": self.code, "message": self.message } })
    }
}

/// Stable wire code of a core refusal. No wildcard: a new core error forces a decision here.
fn core_code(error: &CoreError) -> &'static str {
    match error {
        // A client-supplied value of the wrong shape. An app refusal about a path (`InvalidPath`)
        // stays internal because no tool takes one; it would need its own code the day one does.
        CoreError::InvalidId(_)
        | CoreError::ReservedId(_)
        | CoreError::EmptyKind
        | CoreError::UnknownState(_)
        | CoreError::UnknownEvent(_)
        | CoreError::UnknownRule(_)
        | CoreError::InvalidRuleName(_)
        | CoreError::InvalidRef(_) => "invalid_value",
        CoreError::UnknownNode(_) => "unknown_node",
        CoreError::UnknownAdr(_) => "unknown_adr",
        CoreError::InvalidAdr(_) => "invalid_adr",
        CoreError::UnknownEdge(_) => "unknown_edge",
        CoreError::UnknownMachine(_) => "unknown_machine",
        CoreError::DuplicateNode(_)
        | CoreError::DuplicateEdge(_)
        | CoreError::DuplicateStateId(_)
        | CoreError::DuplicateTransitionId(_) => "duplicate_id",
        CoreError::UnknownParent { .. }
        | CoreError::Cycle(_)
        | CoreError::DanglingEdge { .. }
        | CoreError::HasChildren { .. }
        | CoreError::HasEdges { .. }
        | CoreError::WrongKindForMachine { .. }
        | CoreError::HasMachine(_)
        | CoreError::DiffDoesNotFit(_)
        | CoreError::InvalidModel(_)
        | CoreError::UnknownTarget { .. }
        | CoreError::StateChildrenOnLeaf { .. }
        | CoreError::StateWithoutChildren { .. }
        | CoreError::StateMissingInitial { .. }
        | CoreError::StateUnexpectedInitial { .. }
        | CoreError::StateInitialNotChild { .. }
        | CoreError::StateFinalWithTransitions { .. } => "invalid_model",
        CoreError::InvalidOp(_) => "invalid_op",
        CoreError::InvalidTransition { .. } => "invalid_transition",
        CoreError::GuardFailed { .. } => "guard_failed",
        CoreError::ClockOutOfRange(_)
        | CoreError::EntropyExhausted(_)
        | CoreError::EntropyUnavailable(_)
        | CoreError::UnexpectedPath(_)
        | CoreError::BadJson { .. }
        | CoreError::IdMismatch { .. }
        | CoreError::Encode(_)
        | CoreError::UnsupportedFormatVersion(..)
        | CoreError::CodebaseVersion(..)
        | CoreError::MissingManifest
        | CoreError::InvalidCodebase { .. }
        | CoreError::RuleCodebaseUnused(..)
        | CoreError::EmptyProjectName
        | CoreError::InvalidDefaultBranch(..)
        | CoreError::EmptyVocabularyName(..)
        | CoreError::EmptyLevelName(..)
        | CoreError::DuplicateVocabularyName { .. }
        | CoreError::InvalidAreaName(..)
        | CoreError::InvalidColor { .. }
        | CoreError::DuplicateLevelDepth(..)
        | CoreError::InvalidChildBounds { .. }
        | CoreError::InvalidSeparator(..)
        | CoreError::EmptySlug { .. }
        | CoreError::InvalidEngineId(_)
        | CoreError::UnknownRuleSeverity(_)
        | CoreError::UnsupportedRuleFormat(_)
        | CoreError::ReservedRuleName(_)
        | CoreError::EmptyRuleMessage(_)
        | CoreError::EmptyRuleWhen(_)
        | CoreError::EmptyRuleClause(_)
        | CoreError::EmptyRuleGlobs(_)
        | CoreError::InvalidPackName(_)
        | CoreError::InvalidPackVersion(_)
        | CoreError::DuplicatePackRule(..)
        | CoreError::UnsupportedPackFormat(_)
        | CoreError::EmptyPack(_)
        | CoreError::DuplicatePackPin(_)
        | CoreError::RuleNameMismatch { .. } => CODE_INTERNAL,
    }
}

/// Only a rule name the client got wrong is the client's fault; a rule naming an engine nobody
/// registered, or a failing built-in, is the server's.
fn rules_code(error: &cel_rules::Error) -> &'static str {
    match error {
        cel_rules::Error::UnknownRule(_) | cel_rules::Error::BadGlob { .. } => "invalid_value",
        cel_rules::Error::DuplicateEngine(_)
        | cel_rules::Error::UnknownEngine(_)
        | cel_rules::Error::UnsupportedSpec { .. }
        | cel_rules::Error::SourceRead { .. }
        | cel_rules::Error::InvalidBuiltinName(_) => CODE_INTERNAL,
    }
}

/// Stable wire code of an app refusal. No wildcard: a new app error forces a decision here.
pub fn code_of(error: &AppError) -> &'static str {
    match error {
        AppError::Core(core) => core_code(core),
        AppError::Apply(_) => "invalid_op",
        AppError::InvalidLayerName { .. } => "invalid_layer_name",
        AppError::UnknownLayer(_) => "unknown_layer",
        AppError::LayerExists(_) => "layer_exists",
        AppError::DuplicateLayer(_) => "duplicate_layer",
        AppError::StaleVersion { .. } | AppError::RefMovedUnderVersion { .. } => "stale_version",
        AppError::LayerNotEditable { .. } | AppError::BranchLayerNotEditable { .. } => "layer_not_editable",
        AppError::LayerTerminal { .. } => "layer_terminal",
        AppError::CodeNotMerged { .. } => "code_not_merged",
        AppError::LayerDoesNotFit { .. } => "layer_does_not_fit",
        AppError::ModelNotOwned => "model_not_owned",
        AppError::PushNotSetUp => "push_not_set_up",
        AppError::NothingToPush { .. } => "nothing_to_push",
        AppError::LayerSuperseded { .. } => "layer_superseded",
        AppError::LayerNotPushed { .. } => "layer_not_pushed",
        AppError::BranchNotLinked { .. } => "branch_not_linked",
        AppError::TooManyBranches { .. } => "too_many_branches",
        AppError::UnknownPlan(_) => "unknown_plan",
        AppError::UnknownReference(_) => "unknown_reference",
        AppError::PlanExists(_) => "plan_exists",
        AppError::InvalidPlan(_) => "invalid_plan",
        AppError::PlanCycle { .. } => "plan_cycle",
        AppError::PlanHasParent { .. } => "plan_has_parent",
        AppError::ChildPlanIncomplete { .. } => "child_plan_incomplete",
        AppError::PlanInUse { .. } => "plan_in_use",
        AppError::PlanNotTopLevel { .. } => "plan_not_top_level",
        AppError::PlanInRelease { .. } => "plan_in_release",
        AppError::UnknownRelease(_) => "unknown_release",
        AppError::ReleaseExists(_) => "release_exists",
        AppError::InvalidRelease(_) => "invalid_release",
        AppError::ReleaseShipped(_) => "release_shipped",
        AppError::ReleaseNotReady { .. } => "release_not_ready",
        AppError::ReleaseInUse { .. } => "release_in_use",
        AppError::NeedNotInRelease { .. } => "need_not_in_release",
        AppError::EmptyQuery => "empty_query",
        AppError::InvalidRev { .. } => "invalid_revision",
        AppError::UnknownRevision { .. } | AppError::BranchNotFound(_) => "unknown_revision",
        AppError::NoDefaultBranch => "no_default_branch",
        AppError::UnknownCodebase(_) => "unknown_codebase",
        AppError::CodebaseRequired(_) => "codebase_required",
        AppError::CodebaseNotCloned(_) | AppError::NoCloneDir => "codebase_not_cloned",
        AppError::StaleModel { .. }
        | AppError::ModelExists(_)
        | AppError::Locked { .. }
        | AppError::RemoteLocked { .. }
        | AppError::StalePush { .. }
        | AppError::PushRejected { .. }
        | AppError::UnresolvedConflicts { .. }
        | AppError::ConflictNotOpen { .. }
        | AppError::ConflictMoved { .. }
        | AppError::ConflictStillNeeded { .. }
        | AppError::WorkingStateChanged { .. }
        | AppError::LineageMismatch { .. }
        | AppError::BranchNameClash { .. } => "model_conflict",
        AppError::NoRemote { .. }
        | AppError::LayerGcUnsupported
        | AppError::LocksAtomic { .. }
        | AppError::UnknownLock(_)
        | AppError::EmptyNarrationText { .. }
        | AppError::NarrationTextTooLong { .. }
        | AppError::NarrationControlChar { .. }
        | AppError::UnknownNarrationWord { .. } => "invalid_value",
        AppError::SshKeyRefused(_) => "ssh_key_refused",
        AppError::TooManyAnnotations { .. } => "too_many_annotations",
        AppError::UnknownAnnotation { .. } => "unknown_annotation",
        AppError::UnknownAnchor { .. } => "unknown_anchor",
        AppError::Rules(rules) => rules_code(rules),
        AppError::InvalidConfig(_)
        | AppError::InvalidSource { .. }
        | AppError::MissingSeparator(_)
        | AppError::BaseSource(_)
        | AppError::LayerSource { .. }
        | AppError::Extract(_)
        | AppError::MissingCel(_)
        | AppError::GitSpawn(_)
        | AppError::GitFailed { .. }
        | AppError::GitTimeout { .. }
        | AppError::Io { .. }
        | AppError::NotUtf8(_)
        | AppError::UnsupportedEntry(_)
        | AppError::ClockBeforeEpoch
        | AppError::Store(_)
        | AppError::UnsupportedRecord { .. }
        | AppError::CorruptRecord { .. }
        | AppError::UnknownLayerStore(_)
        | AppError::Facts(_)
        | AppError::InvalidRepo { .. }
        | AppError::InvalidPath { .. }
        | AppError::DefaultBranchCycle(_)
        | AppError::InvalidTreeHash { .. }
        | AppError::GitOutput { .. }
        | AppError::UnknownBackend { .. }
        | AppError::DuplicateBackend(_)
        | AppError::InvalidStoreSpec { .. }
        | AppError::SecretInLocation
        | AppError::StoreConfigFile { .. }
        | AppError::StoreChoiceNotReadBack { .. }
        | AppError::InvalidStoreValue { .. }
        | AppError::InvalidBranch { .. }
        | AppError::NoStoredModel { .. }
        | AppError::ReadOnlyBranch { .. }
        | AppError::StoreInCodebase { .. }
        | AppError::DetachedHead
        | AppError::UnsafeCelDir(_)
        | AppError::StoreLayout { .. }
        | AppError::ModelTooLarge { .. }
        | AppError::UnsupportedModelAt { .. }
        | AppError::InvalidTrailer { .. }
        | AppError::NoUserConfigDir
        | AppError::InvalidWorkingState { .. }
        | AppError::MissingCredentials { .. }
        | AppError::StoreAuth { .. }
        | AppError::StoreUnavailable { .. }
        | AppError::ClientRuntime { .. }
        | AppError::EnvNotUnicode { .. }
        | AppError::ObjectTooLarge { .. }
        | AppError::StoreRefused { .. }
        | AppError::CorruptStore { .. }
        | AppError::StoreEncoding { .. }
        | AppError::ConditionsIgnored { .. }
        // Only the server's own follower of codebases meets these two.
        | AppError::CodebaseFolder { .. } => CODE_INTERNAL,
    }
}

impl From<AppError> for ToolError {
    /// Internal failures are logged here, once, and reach the client as a generic message.
    fn from(error: AppError) -> Self {
        let code = code_of(&error);
        if code == CODE_INTERNAL {
            tracing::error!(%error, "tool call failed internally");
            return Self::new(code, INTERNAL_MESSAGE);
        }
        Self::new(code, error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use cel_app::{Error as AppError, NarrationField, StoreOperation};
    use cel_core::{ApplyError, Guard, Id, LifecycleEvent, LifecycleState};

    use super::*;

    fn id(raw: &str) -> Id {
        Id::new(raw).expect("test ids are valid")
    }

    fn rule(raw: &str) -> cel_core::RuleName {
        cel_core::RuleName::new(raw).expect("test rule names are valid")
    }

    #[test]
    fn test_code_of_one_row_per_wire_code() {
        let cases: Vec<(&str, AppError)> = vec![
            ("invalid_value", CoreError::InvalidId("!".into()).into()),
            ("unknown_node", CoreError::UnknownNode(id("n")).into()),
            ("unknown_edge", CoreError::UnknownEdge(id("e")).into()),
            ("unknown_machine", CoreError::UnknownMachine(id("n")).into()),
            ("duplicate_id", CoreError::DuplicateNode(id("n")).into()),
            ("invalid_model", CoreError::Cycle(id("n")).into()),
            ("invalid_op", CoreError::InvalidOp("x".into()).into()),
            ("invalid_op", ApplyError { index: 0, source: CoreError::UnknownNode(id("n")) }.into()),
            (
                "invalid_transition",
                CoreError::InvalidTransition { from: LifecycleState::Drafting, event: LifecycleEvent::Merge }.into(),
            ),
            (
                "guard_failed",
                CoreError::GuardFailed {
                    from: LifecycleState::Proposed,
                    event: LifecycleEvent::Approve,
                    guard: Guard::HasSpec,
                }
                .into(),
            ),
            ("internal", CoreError::ClockOutOfRange(1).into()),
            ("internal", CoreError::EntropyExhausted(1).into()),
            ("invalid_layer_name", AppError::InvalidLayerName { name: "x".into(), reason: "r".into() }),
            ("unknown_layer", AppError::UnknownLayer("x".into())),
            ("unknown_plan", AppError::UnknownPlan("x".into())),
            ("unknown_reference", AppError::UnknownReference(cel_core::Mention::Plan("x".into()))),
            ("plan_exists", AppError::PlanExists("x".into())),
            ("invalid_plan", cel_core::PlanError::Cycle.into()),
            ("plan_cycle", AppError::PlanCycle { plan: "x".into(), child: "y".into() }),
            ("plan_has_parent", AppError::PlanHasParent { plan: "x".into(), parent: "y".into() }),
            (
                "child_plan_incomplete",
                AppError::ChildPlanIncomplete { node: cel_core::PlanNodeId::new("a").unwrap(), child: "y".into() },
            ),
            ("plan_in_use", AppError::PlanInUse { plan: "x".into(), parent: "y".into() }),
            ("plan_not_top_level", AppError::PlanNotTopLevel { plan: "x".into(), parent: "y".into() }),
            ("plan_in_release", AppError::PlanInRelease { plan: "x".into(), release: "r".into() }),
            ("unknown_release", AppError::UnknownRelease("x".into())),
            ("release_exists", AppError::ReleaseExists("x".into())),
            ("invalid_release", cel_core::ReleaseError::NeedCycle.into()),
            ("release_shipped", AppError::ReleaseShipped("x".into())),
            (
                "release_not_ready",
                AppError::ReleaseNotReady { release: "x".into(), status: cel_core::ReleaseStatus::Planned },
            ),
            ("release_in_use", AppError::ReleaseInUse { release: "x".into(), plan: "p".into() }),
            ("need_not_in_release", AppError::NeedNotInRelease { release: "x".into(), plan: "p".into() }),
            ("layer_exists", AppError::LayerExists("x".into())),
            ("duplicate_layer", AppError::DuplicateLayer("x".into())),
            ("stale_version", AppError::StaleVersion { name: "x".into(), expected: 1, actual: 2 }),
            ("layer_not_editable", AppError::LayerNotEditable { layer: "x".into(), state: LifecycleState::Proposed }),
            ("layer_not_editable", AppError::BranchLayerNotEditable { layer: "x".into() }),
            ("code_not_merged", AppError::CodeNotMerged { layer: "x".into(), branches: "api feat".into() }),
            ("layer_does_not_fit", AppError::LayerDoesNotFit { layer: "x".into(), issues: "i".into() }),
            ("model_not_owned", AppError::ModelNotOwned),
            ("push_not_set_up", AppError::PushNotSetUp),
            ("nothing_to_push", AppError::NothingToPush { layer: "x".into() }),
            ("layer_superseded", AppError::LayerSuperseded { layer: "x".into() }),
            ("layer_not_pushed", AppError::LayerNotPushed { layer: "x".into(), reason: "r".into() }),
            ("layer_terminal", AppError::LayerTerminal { layer: "x".into(), state: LifecycleState::Merged }),
            ("empty_query", AppError::EmptyQuery),
            ("invalid_revision", AppError::InvalidRev { rev: "-x".into() }),
            ("unknown_revision", AppError::UnknownRevision { rev: "nope".into() }),
            ("unknown_revision", AppError::BranchNotFound("nope".into())),
            ("no_default_branch", AppError::NoDefaultBranch),
            ("invalid_value", CoreError::InvalidRuleName("!".into()).into()),
            ("invalid_value", cel_rules::Error::UnknownRule(rule("nope")).into()),
            ("internal", cel_rules::Error::UnknownEngine(cel_core::EngineId::new("x").expect("engine")).into()),
            ("model_conflict", AppError::StaleModel { branch: "main".into() }),
            ("model_conflict", AppError::ModelExists(".cel/x".into())),
            ("model_conflict", AppError::Locked { branch: "main".into(), expires_ms: 1 }),
            ("model_conflict", AppError::BranchNameClash { branch: "a/b".into(), existing: "a".into() }),
            ("model_conflict", AppError::LineageMismatch { branch: "main".into() }),
            ("model_conflict", AppError::WorkingStateChanged { branch: "main".into() }),
            ("invalid_value", AppError::NoRemote { backend: "local-dir".into() }),
            ("invalid_value", AppError::LocksAtomic { backend: "sidecar".into() }),
            ("invalid_value", AppError::UnknownLock("0123456789abcdef0123456789abcdef".into())),
            ("invalid_value", AppError::EmptyNarrationText { field: NarrationField::Annotation }),
            ("invalid_value", AppError::NarrationTextTooLong { field: NarrationField::Author, size: 2, limit: 1 }),
            (
                "invalid_value",
                AppError::NarrationControlChar { field: NarrationField::Description, character: '\u{7}' },
            ),
            ("invalid_value", AppError::UnknownNarrationWord { field: NarrationField::Kind, value: "x".into() }),
            ("too_many_annotations", AppError::TooManyAnnotations { layer: "x".into(), limit: 1 }),
            ("unknown_annotation", AppError::UnknownAnnotation { layer: "x".into(), id: id("a") }),
            ("unknown_anchor", AppError::UnknownAnchor { layer: "x".into(), anchor: cel_app::Anchor::Node(id("n")) }),
            ("internal", AppError::ModelTooLarge { what: "files", limit: 1 }),
            ("internal", AppError::Store("disk".into())),
            ("internal", AppError::MissingCredentials { store: "s3://b".into(), tried: "env".into() }),
            ("internal", AppError::StoreAuth { store: "s3://b".into(), status: 403 }),
            (
                "internal",
                AppError::StoreUnavailable { store: "s3://b".into(), operation: StoreOperation::Get, attempts: 3 },
            ),
            ("internal", AppError::ClientRuntime { store: "s3://b".into(), source: std::io::Error::other("x") }),
            ("internal", AppError::EnvNotUnicode { name: "AWS_REGION" }),
            ("internal", AppError::ObjectTooLarge { store: "s3://b".into(), key: "k".into(), limit: 1 }),
            ("internal", AppError::StoreRefused { store: "s3://b".into(), status: 400 }),
            ("internal", AppError::CorruptStore { store: "s3://b".into(), key: "k".into(), reason: "r" }),
            ("internal", AppError::StoreEncoding { store: "s3://b".into(), key: "k".into(), reason: "r" }),
            ("internal", AppError::ConditionsIgnored { store: "s3://b".into() }),
            ("internal", AppError::InvalidPath { path: "../x".into(), reason: "r" }),
        ];
        for (code, error) in cases {
            assert_eq!(code_of(&error), code, "{error}");
        }
    }

    #[test]
    fn test_invalid_path_is_internal_and_its_message_is_hidden() {
        let error = ToolError::from(AppError::InvalidPath { path: "../secret".into(), reason: "bad" });
        assert_eq!(error.code, CODE_INTERNAL);
        assert!(!error.message.contains("secret"), "{}", error.message);
    }

    #[test]
    fn test_internal_refusals_hide_their_detail() {
        let error =
            ToolError::from(AppError::Io { path: "/secret/path".into(), source: std::io::Error::other("boom") });
        assert_eq!(error.code, CODE_INTERNAL);
        assert!(!error.message.contains("/secret"), "{}", error.message);
    }
}
