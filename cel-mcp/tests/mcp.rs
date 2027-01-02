use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use cel_app::{App, AppConfig, FactSource, InMemoryLayerStore, LayerSeed, NeverMerged};
use cel_core::{Cel, Clock, Entropy, LifecycleEvent, Model, RuleDef, RuleName};
use cel_mcp::{CelMcp, TOOL_GENERATE_SPEC};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation, JsonObject,
};
use rmcp::service::{NotificationContext, RunningService};
use rmcp::{ClientHandler, RoleClient, ServiceExt};
use serde_json::{Value, json};

const ALWAYS: [&str; 38] = [
    "list_layers",
    "create_layer",
    "create_or_select",
    "select_layer",
    "diagram",
    "check_rules",
    "list_rules",
    "preview_rule",
    "save_rule",
    "list_adrs",
    "get_adr",
    "record_adr",
    "search",
    "diff",
    "impact",
    "describe_code_change",
    "link_branch",
    "unlink_branch",
    "promote_layer",
    "push_layer",
    "new_id",
    "set_layer_description",
    "annotate",
    "list_annotations",
    "resolve_annotation",
    "list_plans",
    "create_plan",
    "get_plan",
    "update_plan",
    "plan_start",
    "plan_done",
    "plan_chat",
    "list_releases",
    "create_release",
    "get_release",
    "update_release",
    "delete_plan",
    "apply_ops",
];
const LAYER: &str = "feat/x";
const NOTIFICATION_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone, Default)]
struct FakeClock(Arc<AtomicU64>);

impl Clock for FakeClock {
    fn now_millis(&self) -> u64 {
        1_000 + self.0.fetch_add(1, Ordering::SeqCst)
    }
}

struct CountingEntropy(u8);

impl Entropy for CountingEntropy {
    fn fill(&mut self, buf: &mut [u8]) -> Result<(), cel_core::Error> {
        buf.fill(0);
        buf[0] = self.0;
        self.0 = self.0.wrapping_add(1);
        Ok(())
    }
}

struct MergedFacts;

impl FactSource for MergedFacts {
    fn head_is_ancestor_of_main(&self, _layer: &str) -> Result<bool, cel_app::Error> {
        Ok(true)
    }
}

#[derive(Clone, Default)]
struct Recorder(Arc<AtomicUsize>, Option<&'static str>);

impl ClientHandler for Recorder {
    fn get_info(&self) -> ClientConfig {
        match self.1 {
            Some(name) => ClientConfig::new(ClientCapabilities::default(), Implementation::new(name, "0")),
            None => ClientConfig::default(),
        }
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

type Client = RunningService<RoleClient, Recorder>;
type TestApp = App<FakeClock, CountingEntropy>;

struct Session {
    client: Client,
    notifications: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}

fn new_app(facts: Arc<dyn FactSource>) -> Arc<TestApp> {
    let app = App::new(
        Arc::new(InMemoryLayerStore::new()),
        facts,
        FakeClock::default(),
        CountingEntropy(0),
        AppConfig::default(),
    )
    .expect("app");
    Arc::new(app)
}

async fn connect(app: &Arc<TestApp>) -> Session {
    connect_as(app, None).await
}

async fn connect_as(app: &Arc<TestApp>, client_name: Option<&'static str>) -> Session {
    let (server_end, client_end) = tokio::io::duplex(64 * 1024);
    let handler = CelMcp::new(Arc::clone(app));
    let server = tokio::spawn(async move {
        let running = handler.serve(server_end).await.expect("server handshake");
        running.waiting().await.expect("server run");
    });
    let recorder = Recorder(Arc::default(), client_name);
    let notifications = Arc::clone(&recorder.0);
    let client = recorder.serve(client_end).await.expect("client handshake");
    Session { client, notifications, server }
}

async fn session_with(facts: Arc<dyn FactSource>) -> Session {
    connect(&new_app(facts)).await
}

async fn session() -> Session {
    session_with(Arc::new(NeverMerged)).await
}

/// A session whose active layer `LAYER` mirrors a branch: only such a layer can merge, because
/// a draft has no branch head for the facts to place in main.
async fn branch_session(facts: Arc<dyn FactSource>) -> Session {
    let app = new_app(facts);
    app.load_read_only_layer(LAYER, &Model::new(), &LayerSeed::default()).expect("branch layer");
    let s = connect(&app).await;
    s.ok("select_layer", json!({ "name": LAYER })).await;
    s
}

fn object(value: Value) -> JsonObject {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

fn text_of(result: &CallToolResult) -> String {
    result.content[0].as_text().expect("text content").text.clone()
}

impl Session {
    async fn call(&self, name: &'static str, args: Value) -> CallToolResult {
        let params = CallToolRequestParams::new(name).with_arguments(object(args));
        self.client.call_tool(params).await.unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    async fn ok(&self, name: &'static str, args: Value) -> String {
        let result = self.call(name, args).await;
        assert_eq!(result.is_error, Some(false), "{name}: {}", text_of(&result));
        text_of(&result)
    }

    async fn error_code(&self, name: &'static str, args: Value) -> String {
        let result = self.call(name, args).await;
        assert_eq!(result.is_error, Some(true), "{name} should be refused");
        let body: Value = serde_json::from_str(&text_of(&result)).expect("envelope is JSON");
        assert!(body["error"]["message"].is_string(), "{body}");
        body["error"]["code"].as_str().expect("code").to_owned()
    }

    async fn tool_names(&self) -> Vec<String> {
        let tools = self.client.list_all_tools().await.expect("list_tools");
        tools.into_iter().map(|tool| tool.name.into_owned()).collect()
    }

    /// Ends the session and checks the server task finished without panicking.
    async fn finish(self) {
        self.client.cancel().await.expect("client cancel");
        self.server.await.expect("server task");
    }

    async fn walk(&self, steps: &[&'static str]) {
        self.ok("create_layer", json!({ "name": LAYER })).await;
        self.take(steps).await;
    }

    async fn take(&self, steps: &[&'static str]) {
        for step in steps {
            self.ok(step, json!({})).await;
        }
    }
}

fn expected(extra: &[&str]) -> Vec<String> {
    ALWAYS.iter().chain(extra).map(|name| (*name).to_owned()).collect()
}

#[tokio::test]
async fn test_tool_list_per_lifecycle_state() {
    let cases: [(&str, &[&'static str], &[&str]); 8] = [
        ("drafting", &[], &[TOOL_GENERATE_SPEC, "propose", "abandon"]),
        ("proposed without spec", &["propose"], &[TOOL_GENERATE_SPEC, "reject", "abandon"]),
        ("proposed with spec", &["propose", "generate_spec"], &[TOOL_GENERATE_SPEC, "reject", "approve", "abandon"]),
        ("approved", &["propose", "generate_spec", "approve"], &[TOOL_GENERATE_SPEC, "start", "abandon"]),
        (
            "implementing",
            &["propose", "generate_spec", "approve", "start"],
            &[TOOL_GENERATE_SPEC, "request_review", "abandon"],
        ),
        (
            "in review",
            &["propose", "generate_spec", "approve", "start", "request_review"],
            &[TOOL_GENERATE_SPEC, "changes_requested", "abandon"],
        ),
        ("abandoned", &["abandon"], &["abandon"]),
        ("rejected back to drafting", &["propose", "reject"], &[TOOL_GENERATE_SPEC, "propose", "abandon"]),
    ];
    for (label, steps, extra) in cases {
        let s = session_with(Arc::new(MergedFacts)).await;
        s.walk(steps).await;
        assert_eq!(s.tool_names().await, expected(extra), "{label}");
        s.finish().await;
    }
}

#[tokio::test]
async fn test_tool_list_offers_merge_for_a_branch_layer_in_main() {
    let s = branch_session(Arc::new(MergedFacts)).await;
    s.take(&["propose", "generate_spec", "approve", "start", "request_review"]).await;
    assert_eq!(s.tool_names().await, expected(&[TOOL_GENERATE_SPEC, "changes_requested", "merge", "abandon"]));
    s.take(&["merge"]).await;
    assert_eq!(s.tool_names().await, expected(&["abandon"]));
    s.finish().await;
}

#[tokio::test]
async fn test_tool_list_without_active_layer_is_the_fixed_set() {
    let s = session().await;
    assert_eq!(s.tool_names().await, expected(&["abandon"]));
    s.finish().await;
}

#[tokio::test]
async fn test_tool_schemas_are_strict_objects() {
    let required: [(&str, &[&str]); 5] = [
        ("create_layer", &["name"]),
        ("select_layer", &["name"]),
        ("search", &["query"]),
        ("apply_ops", &["ops"]),
        ("propose", &[]),
    ];
    let s = session().await;
    s.ok("create_layer", json!({ "name": LAYER })).await;
    let tools = s.client.list_all_tools().await.expect("list");
    for tool in &tools {
        let schema = &tool.input_schema;
        assert_eq!(schema.get("type"), Some(&json!("object")), "{}", tool.name);
        assert_eq!(schema.get("additionalProperties"), Some(&json!(false)), "{}", tool.name);
    }
    for (name, fields) in required {
        let tool = tools.iter().find(|t| t.name == name).unwrap_or_else(|| panic!("{name} listed"));
        let got: Vec<&str> = tool
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        assert_eq!(got, fields, "{name}");
    }
    s.finish().await;
}

#[tokio::test]
async fn test_event_tools_describe_their_event() {
    let mut seen = std::collections::BTreeSet::new();
    let in_review: &[&'static str] = &["propose", "generate_spec", "approve", "start", "request_review"];
    let paths: [(bool, &[&'static str]); 5] = [
        (false, &[]),
        (false, &["propose", "generate_spec"]),
        (true, in_review),
        (false, &["propose", "generate_spec", "approve", "start"]),
        (false, &["propose", "generate_spec", "approve"]),
    ];
    for (branch, steps) in paths {
        let s = if branch {
            let s = branch_session(Arc::new(MergedFacts)).await;
            s.take(steps).await;
            s
        } else {
            let s = session_with(Arc::new(MergedFacts)).await;
            s.walk(steps).await;
            s
        };
        for tool in s.client.list_all_tools().await.expect("list") {
            if let Ok(event) = tool.name.parse::<LifecycleEvent>() {
                let description = tool.description.as_deref().unwrap_or_default();
                assert!(description.contains(event.as_str()), "{}: {description}", tool.name);
                assert!(tool.input_schema.get("properties").is_none_or(|p| p == &json!({})), "{}", tool.name);
                seen.insert(event);
            }
        }
        s.finish().await;
    }
    let all: std::collections::BTreeSet<_> = LifecycleEvent::ALL.into_iter().collect();
    assert_eq!(seen, all, "every event tool was offered in some state");
}

#[tokio::test]
async fn test_agent_flow_from_draft_to_approved() {
    let s = session().await;
    s.ok("create_layer", json!({ "name": LAYER })).await;
    let id = serde_json::from_str::<Value>(&s.ok("new_id", json!({})).await).expect("json")["id"]
        .as_str()
        .expect("id")
        .to_owned();
    let node = json!({"id": id, "kind": "service", "name": "Billing", "parent_id": null,
        "tags": [], "contract": "", "code_refs": []});
    let applied = s.ok("apply_ops", json!({ "ops": [{"op": "add_node", "node": node}] })).await;
    assert!(applied.contains(&format!("node:{id}")), "{applied}");

    let diff: Value = serde_json::from_str(&s.ok("diff", json!({})).await).expect("json");
    assert_eq!(diff["layer"]["name"], LAYER);
    assert_eq!(diff["changes"][0]["ref"], format!("node:{id}"));
    assert_eq!(diff["changes"][0]["kind"], "added");

    let diagram: Value = serde_json::from_str(&s.ok("diagram", json!({ "layers": [LAYER] })).await).expect("json");
    assert_eq!(diagram["nodes"][0]["status"], "added");

    s.ok("propose", json!({})).await;
    assert_eq!(s.error_code("approve", json!({})).await, "guard_failed");
    let spec = s.ok("generate_spec", json!({})).await;
    assert!(spec.contains("Billing"), "{spec}");
    let approved: Value = serde_json::from_str(&s.ok("approve", json!({})).await).expect("json");
    assert_eq!(approved["layer"]["state"], "approved");
    assert_eq!(approved["valid_events"], json!(["start", "abandon"]));
    assert_eq!(s.tool_names().await, expected(&[TOOL_GENERATE_SPEC, "start", "abandon"]));
    s.finish().await;
}

#[tokio::test]
async fn test_list_changed_notification_follows_state_changes() {
    let s = session().await;
    s.ok("create_layer", json!({ "name": LAYER })).await;
    wait_for_notifications(&s, 1).await;
    s.ok("propose", json!({})).await;
    wait_for_notifications(&s, 2).await;
    // The server sends a notification before the response of the call that caused it, so once a
    // later round trip has returned, a notification for `new_id` would already have arrived.
    s.ok("new_id", json!({})).await;
    s.ok("list_layers", json!({})).await;
    assert_eq!(s.notifications.load(Ordering::SeqCst), 2, "a call that changes nothing must not notify");
    s.finish().await;
}

async fn wait_for_notifications(s: &Session, at_least: usize) {
    let deadline = tokio::time::Instant::now() + NOTIFICATION_WAIT;
    while s.notifications.load(Ordering::SeqCst) < at_least {
        assert!(tokio::time::Instant::now() < deadline, "no tools/list_changed after {NOTIFICATION_WAIT:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn test_refusals_use_one_envelope() {
    let cases: [(&str, &str, Value, &str); 9] = [
        ("apply_ops", "apply_ops", json!({"ops": []}), "no_active_layer"),
        ("select unknown", "select_layer", json!({"name": "ghost"}), "unknown_layer"),
        ("bad layer name", "create_layer", json!({"name": "../x"}), "invalid_layer_name"),
        ("empty search", "search", json!({"query": "  "}), "empty_query"),
        ("diff unknown", "diff", json!({"layer": "ghost"}), "unknown_layer"),
        ("no active layer", "diff", json!({}), "no_active_layer"),
        ("event without layer", "propose", json!({}), "no_active_layer"),
        ("impact without a repository", "impact", json!({}), "no_repository"),
        ("describe without a repository", "describe_code_change", json!({"summaries": []}), "no_repository"),
    ];
    for (label, tool, args, code) in cases {
        let s = session().await;
        assert_eq!(s.error_code(tool, args).await, code, "{label}");
        s.finish().await;
    }
}

#[tokio::test]
async fn test_refusals_for_layer_state_and_bad_ops() {
    let s = session().await;
    s.ok("create_layer", json!({ "name": LAYER })).await;
    assert_eq!(s.error_code("create_layer", json!({ "name": LAYER })).await, "layer_exists");
    assert_eq!(s.error_code("apply_ops", json!({"ops": [{"op": "nope"}]})).await, "invalid_op");
    assert_eq!(s.error_code("start", json!({})).await, "invalid_transition");
    s.ok("propose", json!({})).await;
    assert_eq!(s.error_code("apply_ops", json!({"ops": []})).await, "layer_not_editable");
    s.ok("abandon", json!({})).await;
    assert_eq!(s.error_code("generate_spec", json!({})).await, "layer_terminal");
    s.finish().await;
}

#[tokio::test]
async fn test_bad_arguments_are_protocol_errors() {
    let cases: [(&'static str, Value); 6] = [
        ("create_layer", json!({})),
        ("create_layer", json!({"name": 7})),
        ("create_layer", json!({"name": "a", "extra": true})),
        ("apply_ops", json!({"ops": "not an array"})),
        ("diagram", json!({"focus": "bad id!"})),
        ("search", json!({})),
    ];
    for (tool, args) in cases {
        let s = session().await;
        let params = CallToolRequestParams::new(tool).with_arguments(object(args.clone()));
        let error = s.client.call_tool(params).await.expect_err(&format!("{tool} {args}"));
        assert!(error.to_string().contains("-32602"), "{tool} {args}: {error}");
        s.finish().await;
    }
}

#[tokio::test]
async fn test_unknown_tool_is_a_protocol_error() {
    let s = session().await;
    let error = s.client.call_tool(CallToolRequestParams::new("frobnicate")).await.expect_err("unknown");
    let message = error.to_string();
    assert!(message.contains("-32602") && message.contains("frobnicate"), "{message}");
    s.finish().await;
}

#[tokio::test]
async fn test_sessions_on_one_app_keep_independent_active_layers() {
    let app = new_app(Arc::new(NeverMerged));
    let (a, b) = (connect(&app).await, connect(&app).await);
    a.ok("create_layer", json!({ "name": "layer-a" })).await;
    b.ok("create_layer", json!({ "name": "layer-b" })).await;
    for (session, expected) in [(&a, "layer-a"), (&b, "layer-b")] {
        let listed: Value = serde_json::from_str(&session.ok("list_layers", json!({})).await).expect("json");
        assert_eq!(listed["active_layer"], expected);
        let diff: Value = serde_json::from_str(&session.ok("diff", json!({})).await).expect("json");
        assert_eq!(diff["layer"]["name"], expected);
    }
    a.finish().await;
    b.finish().await;
}

#[tokio::test]
async fn test_other_session_changing_the_active_layer_notifies() {
    let app = new_app(Arc::new(NeverMerged));
    let (a, b) = (connect(&app).await, connect(&app).await);
    a.ok("create_layer", json!({ "name": LAYER })).await;
    wait_for_notifications(&a, 1).await;
    b.ok("select_layer", json!({ "name": LAYER })).await;
    b.ok("propose", json!({})).await;
    wait_for_notifications(&a, 2).await;
    assert_eq!(a.tool_names().await, expected(&[TOOL_GENERATE_SPEC, "reject", "abandon"]));
    a.finish().await;
    b.finish().await;
}

/// A `FactSource` that parks the first lookup after `arm` until `release` is called, so a test can
/// act while a request is provably in flight.
struct Gate {
    armed: AtomicBool,
    entered: Mutex<mpsc::Sender<()>>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl FactSource for Gate {
    fn head_is_ancestor_of_main(&self, _layer: &str) -> Result<bool, cel_app::Error> {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.entered.lock().expect("entered").send(()).expect("test is listening");
            self.release.lock().expect("release").recv_timeout(NOTIFICATION_WAIT).expect("test releases the gate");
        }
        Ok(false)
    }
}

/// Abandons a request while its mutation is provably in flight. rmcp 3.12 keeps running the handler
/// after the client aborts, so this passes with or without the detached task in `call_tool`; it
/// guards the abandon path, not the detach itself.
#[tokio::test]
async fn test_abandoned_call_still_commits_and_notifies() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let gate = Arc::new(Gate {
        armed: AtomicBool::new(false),
        entered: Mutex::new(entered_tx),
        release: Mutex::new(release_rx),
    });
    // A branch layer, so the step asks the fact source.
    let s = Arc::new(branch_session(gate.clone()).await);
    wait_for_notifications(&s, 1).await;

    gate.armed.store(true, Ordering::SeqCst);
    let in_flight = tokio::spawn({
        let s = Arc::clone(&s);
        async move { s.call("propose", json!({})).await }
    });
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(NOTIFICATION_WAIT))
        .await
        .expect("join")
        .expect("call in flight");
    in_flight.abort();
    release_tx.send(()).expect("release");

    wait_for_notifications(&s, 2).await;
    let listed: Value = serde_json::from_str(&s.ok("list_layers", json!({})).await).expect("json");
    assert_eq!(listed["layers"][0]["state"], "proposed");
    Arc::into_inner(s).expect("no other owners").finish().await;
}

fn add_node_op(id: &str, parent: Option<&str>, tags: &[&str]) -> Value {
    json!({"op": "add_node", "node": {"id": id, "kind": "service", "name": id, "parent_id": parent,
        "tags": tags, "contract": "", "code_refs": []}})
}

#[tokio::test]
async fn test_diagram_reports_area_changed_below_and_conflicts() {
    let s = session().await;
    s.ok("create_layer", json!({ "name": "one" })).await;
    s.ok("apply_ops", json!({"ops": [add_node_op("p", None, &["area:core"]), add_node_op("c", Some("p"), &[])]})).await;
    s.ok("create_layer", json!({ "name": "two" })).await;
    s.ok("apply_ops", json!({"ops": [add_node_op("p", None, &[])]})).await;

    let alone: Value = serde_json::from_str(&s.ok("diagram", json!({"layers": ["one"]})).await).expect("json");
    let p = &alone["nodes"][0];
    assert_eq!(
        (p["area"].as_str(), p["changed_below"].as_bool(), p["conflicted"].as_bool()),
        (Some("core"), Some(true), Some(false))
    );

    let both: Value = serde_json::from_str(&s.ok("diagram", json!({"layers": ["one", "two"]})).await).expect("json");
    assert_eq!(both["nodes"][0]["conflicted"], true);
    assert_eq!(both["conflicts"], json!(["node:p"]));
    s.finish().await;
}

/// A base holding one service with no `area:` tag, under a rule that flags such services.
fn app_with_area_rule() -> Arc<TestApp> {
    let app = new_app(Arc::new(NeverMerged));
    let node = json!({"id": "svc", "kind": "service", "name": "svc", "parent_id": null,
        "tags": [], "contract": "", "code_refs": []});
    let mut model = Model::new();
    model.nodes.insert(cel_core::Id::new("svc").expect("id"), serde_json::from_value(node).expect("node"));
    let rule = json!({"format": 1, "name": "needs-area", "engine": "predicate", "severity": "should",
        "message": "services need an area", "spec": {"kind": "service-has-area"}});
    let rule = RuleDef::from_json("test rule", &rule.to_string()).expect("rule");
    let rules = [(RuleName::new("needs-area").expect("name"), rule)].into_iter().collect();
    app.set_base_cel(Cel { manifest: None, guide: None, model, rules }).expect("base");
    app
}

#[tokio::test]
async fn test_check_rules_reports_violations_and_new_ones_for_layers() {
    let s = connect(&app_with_area_rule()).await;
    let base: Value = serde_json::from_str(&s.ok("check_rules", json!({})).await).expect("json");
    assert_eq!(base["violations"][0]["rule"], "needs-area");
    assert_eq!(base["violations"][0]["severity"], "should");
    assert_eq!(base["violations"][0]["element_refs"], json!(["node:svc"]));
    assert!(base.get("new_violations").is_none(), "{base}");

    s.ok("create_layer", json!({ "name": "one" })).await;
    s.ok("apply_ops", json!({"ops": [add_node_op("other", None, &[])]})).await;
    let layered: Value = serde_json::from_str(&s.ok("check_rules", json!({"layers": ["one"]})).await).expect("json");
    assert_eq!(layered["violations"].as_array().map(Vec::len), Some(2));
    assert_eq!(layered["new_violations"].as_array().map(Vec::len), Some(1));
    assert_eq!(layered["new_violations"][0]["element_refs"], json!(["node:other"]));
    s.finish().await;
}

#[tokio::test]
async fn test_check_rules_refuses_an_unknown_or_malformed_rule_name() {
    let s = connect(&app_with_area_rule()).await;
    assert_eq!(s.error_code("check_rules", json!({"rules": ["nope"]})).await, "invalid_value");
    assert_eq!(s.error_code("check_rules", json!({"rules": ["Not A Name!"]})).await, "invalid_value");
    assert_eq!(s.error_code("check_rules", json!({"layers": ["missing"]})).await, "unknown_layer");
    let only: Value = serde_json::from_str(&s.ok("check_rules", json!({"rules": ["needs-area"]})).await).expect("json");
    assert_eq!(only["violations"].as_array().map(Vec::len), Some(1));
    s.finish().await;
}

#[tokio::test]
async fn test_diff_reports_the_violations_the_layer_adds() {
    let s = connect(&app_with_area_rule()).await;
    s.ok("create_layer", json!({ "name": "one" })).await;
    s.ok("apply_ops", json!({"ops": [add_node_op("other", None, &[])]})).await;
    let diff: Value = serde_json::from_str(&s.ok("diff", json!({})).await).expect("json");
    assert_eq!(diff["new_violations"].as_array().map(Vec::len), Some(1));
    assert_eq!(diff["new_violations"][0]["element_refs"], json!(["node:other"]));
    s.finish().await;
}

#[tokio::test]
async fn test_create_or_select_creates_once_then_selects() {
    let s = session().await;
    let created = json_of(&s.ok("create_or_select", json!({ "name": LAYER })).await);
    assert_eq!((created["name"].as_str(), created["state"].as_str()), (Some(LAYER), Some("drafting")));
    s.ok("apply_ops", json!({"ops": [add_node_op("api", None, &[])]})).await;
    s.ok("create_layer", json!({ "name": "other" })).await;

    let selected = json_of(&s.ok("create_or_select", json!({ "name": LAYER })).await);
    assert_eq!(selected["change_count"], 1, "selecting keeps the layer's changes");
    let listed = json_of(&s.ok("list_layers", json!({})).await);
    assert_eq!(listed["active_layer"], LAYER);
    assert_eq!(listed["layers"].as_array().map(Vec::len), Some(2));
    assert_eq!(s.error_code("create_or_select", json!({ "name": "../x" })).await, "invalid_layer_name");
    s.finish().await;
}

#[tokio::test]
async fn test_always_listed_tools_answer_with_the_apps_refusal_in_any_state() {
    let s = session().await;
    assert_eq!(s.error_code("abandon", json!({})).await, "no_active_layer");
    s.ok("create_layer", json!({ "name": LAYER })).await;
    s.take(&["propose"]).await;
    assert_eq!(s.error_code("apply_ops", json!({"ops": []})).await, "layer_not_editable");
    s.take(&["abandon"]).await;
    assert_eq!(s.error_code("abandon", json!({})).await, "invalid_transition");
    assert_eq!(s.error_code("apply_ops", json!({"ops": []})).await, "layer_not_editable");
    for name in ["abandon", "apply_ops", "create_or_select", "check_rules"] {
        assert!(s.tool_names().await.iter().any(|listed| listed == name), "{name} is always listed");
    }
    s.finish().await;
}

#[tokio::test]
async fn test_diagram_output_carries_violations() {
    let s = connect(&app_with_area_rule()).await;
    let diagram: Value = serde_json::from_str(&s.ok("diagram", json!({})).await).expect("json");
    let svc = &diagram["nodes"][0];
    assert_eq!(svc["violations"][0]["rule"], "needs-area");
    assert_eq!(svc["violations"][0]["message"], "services need an area");
    assert_eq!(svc["violations"][0]["invariant_id"], Value::Null);
    assert_eq!(svc["violation_below"], false);
    assert_eq!(diagram["rule_problems"], json!([]));
    s.finish().await;
}

fn json_of(text: &str) -> Value {
    serde_json::from_str(text).expect("tool result is JSON")
}

async fn session_with_node() -> Session {
    let s = session().await;
    s.ok("create_layer", json!({ "name": LAYER })).await;
    s.ok("apply_ops", json!({"ops": [add_node_op("api", None, &[])]})).await;
    s
}

#[tokio::test]
async fn test_narration_tools_round_trip() {
    let s = session_with_node().await;
    let described = json_of(&s.ok("set_layer_description", json!({"text": "adds the api", "author": "ann"})).await);
    assert_eq!(described["layer"], LAYER);
    assert_eq!(described["description"]["text"], "adds the api");
    assert_eq!(described["description"]["author"], "ann");
    assert_eq!(described["description"]["stale"], false);

    let note = json_of(
        &s.ok(
            "annotate",
            json!({"anchor": {"type": "node", "id": "api"}, "kind": "risk", "severity": "must", "text": "no auth"}),
        )
        .await,
    );
    assert_eq!(note["anchor"], json!({"type": "node", "id": "api"}));
    assert_eq!(note["status"], "open");
    let id = note["id"].as_str().expect("id").to_owned();
    s.ok("annotate", json!({"anchor": {"type": "layer"}, "kind": "note", "severity": "info", "text": "fyi"})).await;

    let listed = json_of(&s.ok("list_annotations", json!({})).await);
    assert_eq!(listed["annotations"].as_array().expect("list").len(), 2);
    assert_eq!(listed["annotations"][0]["orphaned"], false);
    assert_eq!(listed["description"]["stale"], false);

    let layer = json_of(&s.ok("select_layer", json!({"name": LAYER})).await);
    assert_eq!(layer["open_annotations"], 2);
    assert_eq!(layer["description_stale"], false);
    assert_eq!(layer["highest_open_severity"], "must");

    let resolved = json_of(&s.ok("resolve_annotation", json!({"id": id, "status": "resolved"})).await);
    assert_eq!(resolved["status"], "resolved");
    let open = json_of(&s.ok("list_annotations", json!({"status": "open"})).await);
    assert_eq!(open["annotations"].as_array().expect("list").len(), 1);
    let closed = json_of(&s.ok("list_annotations", json!({"status": "resolved"})).await);
    assert_eq!(closed["annotations"][0]["id"], id);
    let reopened = json_of(&s.ok("resolve_annotation", json!({"id": id, "status": "open"})).await);
    assert_eq!(reopened["status"], "open");

    s.ok("apply_ops", json!({"ops": [add_node_op("db", None, &[])]})).await;
    let stale = json_of(&s.ok("list_annotations", json!({})).await);
    assert_eq!(stale["description"]["stale"], true);
    s.finish().await;
}

#[tokio::test]
async fn test_narration_author_defaults_to_the_client_name() {
    let s = session_with_node().await;
    let note = json_of(
        &s.ok("annotate", json!({"anchor": {"type": "layer"}, "kind": "gap", "severity": "should", "text": "t"})).await,
    );
    assert_eq!(note["author"], "rmcp");
    s.finish().await;
}

#[tokio::test]
async fn test_narration_author_falls_back_when_the_client_name_is_unusable() {
    let too_long: &'static str = Box::leak("n".repeat(65).into_boxed_str());
    for name in [" ", too_long, "two\nlines"] {
        let app = new_app(Arc::new(NeverMerged));
        let s = connect_as(&app, Some(name)).await;
        s.ok("create_layer", json!({ "name": LAYER })).await;
        let described = json_of(&s.ok("set_layer_description", json!({"text": "d"})).await);
        assert_eq!(described["description"]["author"], "agent", "{name:?}");
        let note = json_of(
            &s.ok("annotate", json!({"anchor": {"type": "layer"}, "kind": "gap", "severity": "should", "text": "t"}))
                .await,
        );
        assert_eq!(note["author"], "agent", "{name:?}");
        assert_eq!(note["status_by"], Value::Null);
        let resolved = json_of(&s.ok("resolve_annotation", json!({"id": note["id"], "status": "resolved"})).await);
        assert_eq!(resolved["status_by"], "agent", "{name:?}");
        s.finish().await;
    }
}

#[tokio::test]
async fn test_resolve_annotation_records_the_client_as_who_changed_it() {
    let s = session_with_node().await;
    let note = json_of(
        &s.ok("annotate", json!({"anchor": {"type": "layer"}, "kind": "gap", "severity": "should", "text": "t"})).await,
    );
    let resolved = json_of(&s.ok("resolve_annotation", json!({"id": note["id"], "status": "dismissed"})).await);
    assert_eq!((resolved["status"].as_str(), resolved["status_by"].as_str()), (Some("dismissed"), Some("rmcp")));
    s.finish().await;
}

#[tokio::test]
async fn test_narration_refusals() {
    let s = session_with_node().await;
    let layer = json!({"type": "layer"});
    let cases: [(&'static str, Value, &str); 7] = [
        ("set_layer_description", json!({"layer": "ghost", "text": "x"}), "unknown_layer"),
        ("set_layer_description", json!({"text": "   "}), "invalid_value"),
        ("set_layer_description", json!({"text": "x", "author": ""}), "invalid_value"),
        (
            "annotate",
            json!({"layer": "ghost", "anchor": layer, "kind": "gap", "severity": "must", "text": "x"}),
            "unknown_layer",
        ),
        (
            "annotate",
            json!({"anchor": {"type": "node", "id": "nope"}, "kind": "gap", "severity": "must", "text": "x"}),
            "unknown_anchor",
        ),
        (
            "annotate",
            json!({"anchor": layer, "kind": "gap", "severity": "must", "text": "x".repeat(100_000)}),
            "invalid_value",
        ),
        (
            "resolve_annotation",
            json!({"id": "0123456789abcdef0123456789abcdef", "status": "resolved"}),
            "unknown_annotation",
        ),
    ];
    for (tool, args, code) in cases {
        assert_eq!(s.error_code(tool, args.clone()).await, code, "{tool} {args}");
    }
    s.finish().await;
}

#[tokio::test]
async fn test_narration_bad_arguments_are_protocol_errors() {
    let layer = || json!({"type": "layer"});
    let s = session_with_node().await;
    let cases: [(&'static str, Value); 6] = [
        ("annotate", json!({"anchor": layer(), "kind": "bug", "severity": "must", "text": "x"})),
        ("annotate", json!({"anchor": layer(), "kind": "gap", "severity": "urgent", "text": "x"})),
        ("list_annotations", json!({"status": "done"})),
        ("annotate", json!({"anchor": {"type": "planet"}, "kind": "gap", "severity": "must", "text": "x"})),
        (
            "annotate",
            json!({"anchor": {"type": "node", "id": "bad id!"}, "kind": "gap", "severity": "must", "text": "x"}),
        ),
        ("set_layer_description", json!({"text": "x", "extra": 1})),
    ];
    for (tool, args) in cases {
        let params = CallToolRequestParams::new(tool).with_arguments(object(args.clone()));
        let error = s.client.call_tool(params).await.expect_err(&format!("{tool} {args}"));
        assert!(error.to_string().contains("-32602"), "{tool} {args}: {error}");
    }
    s.finish().await;
}

#[tokio::test]
async fn test_narration_is_allowed_when_the_layer_is_not_editable_or_terminal() {
    let s = session_with_node().await;
    s.ok("propose", json!({})).await;
    s.ok("set_layer_description", json!({"text": "proposed"})).await;
    s.ok("abandon", json!({})).await;
    s.ok("annotate", json!({"anchor": {"type": "layer"}, "kind": "decision", "severity": "info", "text": "dropped"}))
        .await;
    let listed = json_of(&s.ok("list_annotations", json!({})).await);
    assert_eq!(listed["annotations"].as_array().expect("list").len(), 1);
    s.finish().await;
}

#[tokio::test]
async fn test_narration_word_arguments_are_json_schema_enums() {
    let s = session_with_node().await;
    let tools = s.client.list_all_tools().await.expect("list");
    let words = |tool: &str, field: &str| -> Value {
        let tool = tools.iter().find(|t| t.name == tool).unwrap_or_else(|| panic!("{tool} listed"));
        let schema = Value::Object((*tool.input_schema).clone());
        let property = &schema["properties"][field];
        let reference = property.get("$ref").and_then(Value::as_str).or_else(|| property["anyOf"][0]["$ref"].as_str());
        let name = reference.expect("a reference to the word enum").rsplit('/').next().expect("name").to_owned();
        schema["$defs"][name.as_str()]["enum"].clone()
    };
    assert_eq!(words("annotate", "kind"), json!(["gap", "risk", "question", "decision", "note"]));
    assert_eq!(words("annotate", "severity"), json!(["info", "should", "must"]));
    assert_eq!(words("list_annotations", "status"), json!(["open", "resolved", "dismissed"]));
    assert_eq!(words("resolve_annotation", "status"), json!(["open", "resolved", "dismissed"]));
    s.finish().await;
}

#[tokio::test]
async fn test_resolve_annotation_records_the_author_it_names() {
    let s = session_with_node().await;
    let note = json_of(
        &s.ok("annotate", json!({"anchor": {"type": "layer"}, "kind": "gap", "severity": "should", "text": "t"})).await,
    );
    let resolved =
        json_of(&s.ok("resolve_annotation", json!({"id": note["id"], "status": "resolved", "author": "ann"})).await);
    assert_eq!(resolved["status_by"], "ann");
    assert_eq!(
        s.error_code("resolve_annotation", json!({"id": note["id"], "status": "open", "author": ""})).await,
        "invalid_value"
    );
    s.finish().await;
}

fn add_task(id: &str, from: &str, to: &str) -> Vec<Value> {
    vec![
        json!({"op": "add_node", "id": id, "title": format!("do {id}")}),
        json!({"op": "add_edge", "from": from, "to": id}),
        json!({"op": "add_edge", "from": id, "to": to}),
    ]
}

#[tokio::test]
async fn test_initialize_carries_instructions() {
    let s = session().await;
    let instructions = s.client.peer_info().and_then(|info| info.instructions.clone()).expect("instructions");
    assert_eq!(instructions, cel_mcp::INSTRUCTIONS);
    assert!(instructions.contains("create_plan") && instructions.contains("create_layer"));
    s.finish().await;
}

#[tokio::test]
async fn test_plan_flow_from_create_to_complete() {
    let s = session().await;
    let created = json_of(&s.ok("create_plan", json!({"name": "p", "title": "P", "description": "why"})).await);
    assert_eq!(created["plan"]["description"], "why");
    assert_eq!(created["progress"], json!({"done": 0, "total": 0}));
    assert_eq!(
        created["hints"],
        json!([
            "plan has no release: create_release, then update_plan set_release",
            "plan has no steps: add them with update_plan"
        ])
    );
    s.ok("create_release", json!({"name": "r", "title": "R"})).await;
    s.ok("update_plan", json!({"name": "p", "ops": [{"op": "set_release", "release": "r"}]})).await;

    let mut ops = add_task("a", "start", "b");
    ops.extend([
        json!({"op": "add_node", "id": "b", "title": "do b"}),
        json!({"op": "add_edge", "from": "b", "to": "complete"}),
        json!({"op": "add_ref", "id": "a", "ref": {"path": "src/a.rs"}}),
    ]);
    let updated = json_of(&s.ok("update_plan", json!({"name": "p", "ops": ops})).await);
    assert_eq!(updated["progress"], json!({"done": 0, "total": 2}));
    assert_eq!(updated["ready"], json!(["a"]));
    assert_eq!(updated["hints"], json!(["no task started: plan_start one of the ready nodes: a"]));

    let listed = json_of(&s.ok("list_plans", json!({})).await);
    assert_eq!(
        listed["plans"],
        json!([{
            "name": "p", "title": "P", "done": 0, "total": 2, "parent": null,
            "complete": false, "blocked": [], "unread": 0, "release": "r"
        }])
    );

    let started = json_of(&s.ok("plan_start", json!({"name": "p", "node": "a"})).await);
    assert_eq!(started["hints"], json!(["node a has no layer: create_layer then update_plan link_layer"]));
    let after_a = json_of(&s.ok("plan_done", json!({"name": "p", "node": "a"})).await);
    assert_eq!(after_a["ready"], json!(["b"]));
    s.ok("plan_start", json!({"name": "p", "node": "b"})).await;
    let finished = json_of(&s.ok("plan_done", json!({"name": "p", "node": "b"})).await);
    assert_eq!(json_of(&s.ok("list_plans", json!({})).await)["plans"][0]["complete"], true);
    // What agents were told to do before `complete` marked itself.
    assert_eq!(json_of(&s.ok("plan_done", json!({"name": "p", "node": "complete"})).await), finished);
    assert_eq!(finished["progress"], json!({"done": 2, "total": 2}));
    assert_eq!(finished["hints"].as_array().expect("hints").len(), 2, "two done tasks have no layer link");
    assert_eq!(json_of(&s.ok("get_plan", json!({"name": "p"})).await), finished);

    s.ok("delete_plan", json!({"name": "p"})).await;
    assert_eq!(s.error_code("get_plan", json!({"name": "p"})).await, "unknown_plan");
    s.finish().await;
}

#[tokio::test]
async fn test_plan_refusals() {
    let s = session().await;
    s.ok("create_plan", json!({"name": "p", "title": "P"})).await;
    let mut ops = add_task("a", "start", "complete");
    ops.extend(add_task("b", "a", "complete"));
    s.ok("update_plan", json!({"name": "p", "ops": ops})).await;

    assert_eq!(s.error_code("create_plan", json!({"name": "p", "title": "P"})).await, "plan_exists");
    assert_eq!(s.error_code("plan_start", json!({"name": "p", "node": "b"})).await, "invalid_plan");
    assert_eq!(s.error_code("plan_done", json!({"name": "p", "node": "a"})).await, "invalid_plan");
    assert_eq!(
        s.error_code("update_plan", json!({"name": "p", "ops": [{"op": "add_node", "id": "c", "title": "c"}]})).await,
        "invalid_plan"
    );
    assert_eq!(s.error_code("create_plan", json!({"name": "../x", "title": "P"})).await, "invalid_plan");
    assert_eq!(s.error_code("plan_start", json!({"name": "ghost", "node": "a"})).await, "unknown_plan");
    assert_eq!(s.error_code("delete_plan", json!({"name": "ghost"})).await, "unknown_plan");
    let unchanged = json_of(&s.ok("get_plan", json!({"name": "p"})).await);
    assert_eq!(unchanged["plan"]["nodes"].as_array().expect("nodes").len(), 4);
    s.finish().await;
}

#[tokio::test]
async fn test_nested_plans_flow() {
    let s = session().await;
    s.ok("create_plan", json!({"name": "root", "title": "Root"})).await;
    s.ok("update_plan", json!({"name": "root", "ops": add_task("a", "start", "complete")})).await;

    let kid = json_of(
        &s.ok("create_plan", json!({"name": "kid", "title": "Kid", "parent": {"plan": "root", "node": "a"}})).await,
    );
    assert_eq!(kid["parent"], json!({"plan": "root", "node": "a"}));
    assert_eq!(kid["children"], json!([]));
    let listed = json_of(&s.ok("list_plans", json!({})).await);
    assert_eq!(listed["plans"][0]["parent"], json!({"plan": "root", "node": "a"}));
    assert_eq!(listed["plans"][1]["parent"], json!(null));

    s.ok("plan_start", json!({"name": "root", "node": "a"})).await;
    let root = json_of(&s.ok("get_plan", json!({"name": "root"})).await);
    assert_eq!(
        root["children"],
        json!([{"node": "a", "name": "kid", "title": "Kid", "done": 0, "total": 0, "complete": false}])
    );
    assert!(root["hints"].to_string().contains("work it with get_plan kid"), "{}", root["hints"]);
    assert_eq!(s.error_code("plan_done", json!({"name": "root", "node": "a"})).await, "child_plan_incomplete");
    assert_eq!(s.error_code("delete_plan", json!({"name": "kid"})).await, "plan_in_use");

    s.ok("plan_done", json!({"name": "kid", "node": "complete"})).await;
    let root = json_of(&s.ok("get_plan", json!({"name": "root"})).await);
    assert_eq!(root["children"][0]["complete"], true);
    assert!(root["hints"].to_string().contains("plan_done a is now allowed"), "{}", root["hints"]);
    s.ok("plan_done", json!({"name": "root", "node": "a"})).await;
    s.finish().await;
}

#[tokio::test]
async fn test_nested_plan_refusals() {
    let s = session().await;
    s.ok("create_plan", json!({"name": "root", "title": "Root"})).await;
    s.ok("update_plan", json!({"name": "root", "ops": add_task("a", "start", "complete")})).await;
    s.ok("create_plan", json!({"name": "kid", "title": "Kid", "parent": {"plan": "root", "node": "a"}})).await;
    s.ok("create_plan", json!({"name": "solo", "title": "Solo"})).await;
    s.ok("update_plan", json!({"name": "solo", "ops": add_task("x", "start", "complete")})).await;

    let link = |plan: &str| json!({"name": "solo", "ops": [{"op": "link_plan", "id": "x", "plan": plan}]});
    assert_eq!(s.error_code("update_plan", link("kid")).await, "plan_has_parent");
    assert_eq!(s.error_code("update_plan", link("ghost")).await, "unknown_plan");
    assert_eq!(s.error_code("update_plan", link("solo")).await, "invalid_plan");
    let on_start = json!({"name": "kid", "ops": [{"op": "link_plan", "id": "start", "plan": "root"}]});
    assert_eq!(s.error_code("update_plan", on_start).await, "invalid_plan");
    s.ok("update_plan", json!({"name": "kid", "ops": add_task("k", "start", "complete")})).await;
    let cycle = json!({"name": "kid", "ops": [{"op": "link_plan", "id": "k", "plan": "root"}]});
    assert_eq!(s.error_code("update_plan", cycle).await, "plan_cycle");

    let failed = json!({"name": "late", "title": "L", "parent": {"plan": "root", "node": "start"}});
    assert_eq!(s.error_code("create_plan", failed).await, "invalid_plan");
    assert_eq!(s.error_code("get_plan", json!({"name": "late"})).await, "unknown_plan", "nothing was created");
    s.finish().await;
}

#[tokio::test]
async fn test_a_blocked_node_waits_for_the_person_and_plan_chat_carries_their_answer() {
    let s = session().await;
    s.ok("create_plan", json!({"name": "p", "title": "P"})).await;
    s.ok("update_plan", json!({"name": "p", "ops": add_task("a", "start", "complete")})).await;
    s.ok("plan_start", json!({"name": "p", "node": "a"})).await;
    assert_eq!(
        s.error_code(
            "update_plan",
            json!({"name": "p", "ops": [{"op": "set_status", "id": "a", "status": "blocked"}]})
        )
        .await,
        "invalid_plan"
    );
    let blocked = json_of(
        &s.ok("update_plan", json!({"name": "p", "ops": [{"op": "block", "id": "a", "question": "which database?"}]}))
            .await,
    );
    assert_eq!(blocked["plan"]["nodes"][2]["blocker"], json!("which database?"));
    assert!(
        blocked["hints"].as_array().expect("hints").iter().any(|h| h.as_str().is_some_and(|h| h.contains("plan_chat")))
    );

    let empty = json_of(&s.ok("plan_chat", json!({"name": "p", "say": "I need a database choice", "node": "a"})).await);
    assert_eq!(empty["messages"], json!([]));
    let waiting = json_of(&s.ok("plan_chat", json!({"name": "p", "wait_seconds": 1})).await);
    assert!(
        waiting["hint"].as_str().is_some_and(|h| h.contains("call plan_chat again with wait_seconds")),
        "{waiting}"
    );
    let listed = json_of(&s.ok("list_plans", json!({})).await);
    assert_eq!(listed["plans"][0]["blocked"][0]["question"], json!("which database?"));
    s.finish().await;
}

#[tokio::test]
async fn test_a_reply_survives_an_abandoned_wait_and_repeats_until_confirmed() {
    let app = new_app(Arc::new(NeverMerged));
    let s = connect(&app).await;
    s.ok("create_plan", json!({"name": "p", "title": "P"})).await;
    s.ok("update_plan", json!({"name": "p", "ops": add_task("a", "start", "complete")})).await;
    s.ok("update_plan", json!({"name": "p", "ops": [{"op": "block", "id": "a", "question": "which database?"}]})).await;
    let abandoned =
        tokio::time::timeout(Duration::from_millis(100), s.call("plan_chat", json!({"name": "p", "wait_seconds": 1})));
    assert!(abandoned.await.is_err(), "the client gave up while the server waits");
    app.post_plan_message(
        "p",
        &cel_core::NewMessage::new(cel_core::Author::User, cel_core::Topic::Unstated, "postgres"),
    )
    .expect("reply");
    tokio::time::sleep(Duration::from_millis(1200)).await;

    let heard = json_of(&s.ok("plan_chat", json!({})).await);
    let line = &heard["messages"][0];
    assert_eq!((&line["plan"], &line["node"], &line["text"]), (&json!("p"), &json!("a"), &json!("postgres")));
    assert_eq!(line["question"], "which database?");
    assert_eq!(heard["confirm"], json!({"p": 2}));
    assert_eq!((&line["reply_to"], &line["context"]["thread"][0]["text"]), (&json!(1), &json!("which database?")));
    assert_eq!(line["context"]["step"]["id"], "a");
    assert_eq!(json_of(&s.ok("plan_chat", json!({"name": "p"})).await), heard, "unconfirmed, so sent again");
    let after = json_of(&s.ok("plan_chat", json!({"name": "p", "confirm": heard["confirm"]})).await);
    assert_eq!(after, json!({"messages": [], "confirm": {}, "complete": false}));
    s.ok("plan_start", json!({"name": "p", "node": "a"})).await;
    let said = json_of(&s.ok("plan_chat", json!({"name": "p", "say": "on it: [[step:a]]", "reply_to": 2})).await);
    let answer = app.get_plan("p").expect("plan").message(said["said"].as_u64().expect("id")).cloned().expect("line");
    assert_eq!((answer.reply_to, answer.node.as_ref().map(cel_core::PlanNodeId::as_str)), (Some(2), Some("a")));
    assert_eq!(s.error_code("plan_chat", json!({"name": "p", "say": "[[step:ghost]]"})).await, "unknown_reference");

    assert!(
        s.client
            .call_tool(CallToolRequestParams::new("plan_chat").with_arguments(object(json!({"say": "hi"}))))
            .await
            .is_err()
    );
    assert_eq!(s.error_code("plan_chat", json!({"release": "ghost"})).await, "unknown_release");
    s.finish().await;
}

#[tokio::test]
async fn test_release_flow_groups_plans_orders_them_and_waits_for_the_person_to_ship() {
    let s = session().await;
    let created = json_of(&s.ok("create_release", json!({"name": "r", "title": "Launch", "description": "d"})).await);
    assert_eq!(created["status"], json!("planned"));
    assert_eq!(created["hints"], json!(["release has no plans: create_plan with release set to this release"]));
    assert_eq!(s.error_code("create_release", json!({"name": "r", "title": "again"})).await, "release_exists");

    let api = json_of(&s.ok("create_plan", json!({"name": "api", "title": "API", "release": "r"})).await);
    assert_eq!(api["plan"]["release"], json!("r"));
    assert!(
        !api["hints"].as_array().expect("hints").iter().any(|h| h.as_str().is_some_and(|h| h.contains("no release")))
    );
    s.ok("create_plan", json!({"name": "ui", "title": "UI", "release": "r"})).await;
    assert_eq!(
        s.error_code(
            "create_plan",
            json!({"name": "x", "title": "X", "release": "r", "parent": {"plan": "api", "node": "a"}})
        )
        .await,
        "invalid_value"
    );
    assert_eq!(
        s.error_code("create_plan", json!({"name": "x", "title": "X", "release": "ghost"})).await,
        "unknown_release"
    );

    let ordered = json_of(
        &s.ok("update_release", json!({"name": "r", "ops": [{"op": "add_need", "plan": "ui", "needs": "api"}]})).await,
    );
    assert_eq!(ordered["release"]["needs"], json!([{"plan": "ui", "needs": "api"}]));
    assert_eq!(
        s.error_code("update_release", json!({"name": "r", "ops": [{"op": "add_need", "plan": "api", "needs": "ui"}]}))
            .await,
        "invalid_release"
    );
    assert_eq!(
        s.error_code(
            "update_release",
            json!({"name": "r", "ops": [{"op": "add_need", "plan": "api", "needs": "ghost"}]})
        )
        .await,
        "need_not_in_release"
    );

    for plan in ["api", "ui"] {
        s.ok("update_plan", json!({"name": plan, "ops": add_task("t", "start", "complete")})).await;
        s.ok("plan_start", json!({"name": plan, "node": "t"})).await;
        s.ok("plan_done", json!({"name": plan, "node": "t"})).await;
        s.ok("plan_done", json!({"name": plan, "node": "complete"})).await;
    }
    let ready = json_of(&s.ok("get_release", json!({"name": "r"})).await);
    assert_eq!(ready["status"], json!("ready"));
    assert_eq!(ready["progress"], json!({"done": 2, "total": 2}));
    assert_eq!(ready["hints"], json!(["release is ready: tell the person, who signs it off (you cannot ship it)"]));

    let listed = json_of(&s.ok("list_releases", json!({})).await);
    assert_eq!(listed["releases"][0]["plans"], json!(2));
    assert_eq!(listed["releases"][0]["status"], json!("ready"));
    let plans = json_of(&s.ok("list_plans", json!({})).await);
    assert_eq!(plans["plans"][0]["release"], json!("r"));
    s.finish().await;
}

fn fork_ops() -> Vec<Value> {
    vec![
        json!({"op": "add_decision", "id": "d", "question": "Which store?", "options": [
            {"id": "pg", "label": "Postgres"}, {"id": "lite", "label": "SQLite", "description": "embedded"}
        ]}),
        json!({"op": "add_node", "id": "x", "title": "wire postgres"}),
        json!({"op": "add_node", "id": "y", "title": "wire sqlite"}),
        json!({"op": "add_edge", "from": "start", "to": "d"}),
        json!({"op": "add_branch", "decision": "d", "option": "pg", "to": "x"}),
        json!({"op": "add_branch", "decision": "d", "option": "lite", "to": "y"}),
        json!({"op": "add_edge", "from": "x", "to": "complete"}),
        json!({"op": "add_edge", "from": "y", "to": "complete"}),
    ]
}

fn hint_with(reply: &Value, needle: &str) -> bool {
    reply["hints"].as_array().expect("hints").iter().any(|h| h.as_str().is_some_and(|h| h.contains(needle)))
}

#[tokio::test]
async fn test_a_decision_forks_the_plan_and_deciding_skips_the_other_branch() {
    let s = session().await;
    s.ok("create_plan", json!({"name": "p", "title": "P"})).await;
    let forked = json_of(&s.ok("update_plan", json!({"name": "p", "ops": fork_ops()})).await);
    assert_eq!(forked["ready"], json!(["d"]));
    assert!(hint_with(&forked, "decision d is ready"), "{forked}");
    assert_eq!(s.error_code("plan_done", json!({"name": "p", "node": "d"})).await, "invalid_plan");
    assert_eq!(s.error_code("plan_start", json!({"name": "p", "node": "x"})).await, "invalid_plan");
    assert_eq!(
        s.error_code("update_plan", json!({"name": "p", "ops": [{"op": "decide", "id": "d", "option": "mongo"}]}))
            .await,
        "invalid_plan"
    );
    assert_eq!(
        s.error_code("update_plan", json!({"name": "p", "ops": [{"op": "add_edge", "from": "d", "to": "complete"}]}))
            .await,
        "invalid_plan",
        "an edge out of a decision must name an option"
    );

    let decided = json_of(
        &s.ok("update_plan", json!({"name": "p", "ops": [{"op": "decide", "id": "d", "option": "lite"}]})).await,
    );
    let node = |id: &str| {
        decided["plan"]["nodes"].as_array().expect("nodes").iter().find(|n| n["id"] == id).expect("node").clone()
    };
    assert_eq!(
        (node("d")["status"].clone(), node("x")["status"].clone(), node("y")["status"].clone()),
        (json!("done"), json!("skipped"), json!("proposed"))
    );
    assert_eq!(node("d")["decision"], json!("lite"));
    assert_eq!(decided["ready"], json!(["y"]));
    assert_eq!(decided["progress"], json!({"done": 0, "total": 1}), "the skipped step is not counted");
    assert!(!hint_with(&decided, "decision d is"), "{decided}");
    assert!(hint_with(&decided, "record it with record_adr"), "{decided}");
    let linked = s
        .ok("update_plan", json!({"name": "p", "ops": [{"op": "link_adr", "id": "d", "adr": "adr-use-sqlite"}]}))
        .await;
    assert!(!hint_with(&json_of(&linked), "record_adr"), "{linked}");
    s.finish().await;
}

#[tokio::test]
async fn test_a_blocked_decision_tells_the_agent_to_wait_for_the_person() {
    let s = session().await;
    s.ok("create_plan", json!({"name": "p", "title": "P"})).await;
    s.ok("update_plan", json!({"name": "p", "ops": fork_ops()})).await;
    let asked = json_of(
        &s.ok("update_plan", json!({"name": "p", "ops": [{"op": "block", "id": "d", "question": "Which store?"}]}))
            .await,
    );
    assert!(hint_with(&asked, "decision d is waiting on the person"), "{asked}");
    assert!(!hint_with(&asked, "decision d is ready"), "{asked}");
    s.finish().await;
}

#[tokio::test]
async fn test_a_recorded_decision_is_looked_up_by_node_and_superseded_with_its_history() {
    let s = session().await;
    let first = json!({"title": "Use the bus", "decision": "Publish events.", "reasoning": "Loose coupling.",
        "constraints": "One broker.", "governs": ["api"]});
    assert_eq!(s.error_code("record_adr", first.clone()).await, "no_active_layer");
    s.ok("create_layer", json!({ "name": LAYER })).await;
    s.ok(
        "apply_ops",
        json!({"ops": [add_node_op("api", None, &[]), add_node_op("handler", Some("api"), &[]),
        add_node_op("ui", None, &[])]}),
    )
    .await;
    let recorded = json_of(&s.ok("record_adr", first.clone()).await);
    assert_eq!(recorded["adr"]["id"], "adr-use-the-bus");
    assert_eq!(recorded["adr"]["decided"], "1970-01-01", "dated by the app's clock");

    let ids = |text: String| -> Vec<String> {
        let adrs = json_of(&text)["adrs"].clone();
        adrs.as_array().expect("adrs").iter().map(|a| a["id"].as_str().expect("id").to_owned()).collect()
    };
    assert_eq!(ids(s.ok("list_adrs", json!({"node": "handler"})).await), ["adr-use-the-bus"], "a child inherits it");
    assert!(ids(s.ok("list_adrs", json!({"node": "ui"})).await).is_empty());

    s.ok(
        "record_adr",
        json!({"title": "Call directly", "decision": "d", "reasoning": "r",
        "supersedes": ["adr-use-the-bus"]}),
    )
    .await;
    assert_eq!(ids(s.ok("list_adrs", json!({})).await), ["adr-call-directly"]);
    assert_eq!(ids(s.ok("list_adrs", json!({"include_retired": true})).await).len(), 2);
    let old = json_of(&s.ok("get_adr", json!({"id": "adr-use-the-bus"})).await);
    assert_eq!((&old["adr"]["status"], &old["current"][0]["id"]), (&json!("superseded"), &json!("adr-call-directly")));
    assert_eq!(old["adr"]["constraints"], "One broker.", "history keeps the whole record");

    assert_eq!(s.error_code("record_adr", first).await, "invalid_adr");
    assert_eq!(s.error_code("get_adr", json!({"id": "adr-ghost"})).await, "unknown_adr");
    assert_eq!(s.error_code("list_adrs", json!({"node": "ghost"})).await, "unknown_node");
    s.finish().await;
}
