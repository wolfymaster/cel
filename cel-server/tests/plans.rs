mod common;

use cel_core::{PlanNodeId, PlanOp, PlanStatus};
use common::*;
use serde_json::Value;

fn pid(raw: &str) -> PlanNodeId {
    PlanNodeId::new(raw).expect("plan node id")
}

/// Plan `ship` with one task, `build`, between `start` and `complete`.
fn app_with_plan() -> std::sync::Arc<cel_app::LiveApp> {
    let app = app_with_base();
    app.create_plan("ship", "Ship <it>", "Get it out").expect("plan");
    app.apply_plan_ops(
        "ship",
        &[
            PlanOp::AddNode { id: pid("build"), title: "Build the thing".to_owned(), notes: "careful".to_owned() },
            PlanOp::RemoveEdge { from: pid("start"), to: pid("complete") },
            PlanOp::AddEdge { from: pid("start"), to: pid("build") },
            PlanOp::AddEdge { from: pid("build"), to: pid("complete") },
        ],
    )
    .expect("ops");
    app
}

async fn get(served: &Served, path: &str) -> reqwest::Response {
    reqwest::get(served.url(path)).await.expect("request")
}

#[tokio::test]
async fn test_plans_list_shows_titles_and_progress() {
    let served = serve(app_with_plan()).await;
    let response = get(&served, "/plans").await;
    assert_eq!(response.status(), 200);
    let html = response.text().await.expect("body");
    assert!(html.contains(r#"href="/plans/ship""#) && html.contains("0 of 1 done"), "{html}");
    assert!(html.contains("Ship &lt;it&gt;") && !html.contains("Ship <it>"));
}

#[tokio::test]
async fn test_plans_list_is_friendly_when_empty() {
    let served = serve(app_with_base()).await;
    let html = get(&served, "/plans").await.text().await.expect("body");
    assert!(html.contains("No plans yet"));
}

#[tokio::test]
async fn test_plan_page_draws_nodes_with_statuses_and_inspector() {
    let served = serve(app_with_plan()).await;
    let html = get(&served, "/plans/ship").await.text().await.expect("body");
    assert!(html.contains("Build the thing") && html.contains("careful"), "{html}");
    assert!(html.contains(r#"id="pn-build" class="pn task proposed ready""#), "build is on the frontier: {html}");
    assert!(html.contains("plan-root") && html.contains("/plans/ship/stream"));
    assert!(html.contains(r#"href="/""#) && html.contains(r#"href="/plans""#), "navigation back");
}

#[tokio::test]
async fn test_diagram_page_links_to_plans() {
    let served = serve(app_with_base()).await;
    let html = get(&served, "/").await.text().await.expect("body");
    assert!(html.contains(r#"href="/plans""#));
}

#[tokio::test]
async fn test_unknown_plan_is_a_404_in_the_error_envelope() {
    let served = serve(app_with_base()).await;
    for path in ["/plans/nope", "/plans/nope/stream"] {
        let response = get(&served, path).await;
        assert_eq!(response.status(), 404, "{path}");
        let body: Value = response.json().await.expect("json");
        assert_eq!(body["error"]["code"], "unknown_plan");
    }
}

#[tokio::test]
async fn test_invalid_plan_name_is_a_400() {
    let served = serve(app_with_base()).await;
    let response = get(&served, "/plans/bad%20name").await;
    assert_eq!(response.status(), 400);
    assert_eq!(response.json::<Value>().await.expect("json")["error"]["code"], "invalid_plan_name");
}

async fn open_plan_stream(served: &Served, name: &str) -> SseReader {
    SseReader::open_path(served, &format!("/plans/{name}/stream")).await
}

#[tokio::test]
async fn test_plan_stream_rerenders_when_the_plan_changes() {
    let app = app_with_plan();
    let served = serve(app.clone()).await;
    let mut sse = open_plan_stream(&served, "ship").await;
    let first = sse.until("plan-root").await;
    assert!(first.contains("Build the thing") && first.contains("0 of 1 done"), "{first}");

    app.apply_plan_ops("ship", &[PlanOp::SetStatus { id: pid("build"), status: PlanStatus::InProgress }]).expect("go");
    let patched = sse.until("pn task in-progress").await;
    assert!(patched.contains("event: datastar-patch-elements") && patched.contains("in progress"), "{patched}");
}

#[tokio::test]
async fn test_plan_stream_ignores_other_plans() {
    let app = app_with_plan();
    let served = serve(app.clone()).await;
    let mut sse = open_plan_stream(&served, "ship").await;
    sse.until("plan-root").await;
    app.create_plan("other", "Other", "").expect("plan");
    app.apply_plan_ops("ship", &[PlanOp::SetDescription { description: "changed text".to_owned() }]).expect("ops");
    let next = sse.next_frame().await.expect("frame");
    assert!(next.contains("changed text"), "the other plan's event sent nothing: {next}");
}

#[tokio::test]
async fn test_posting_a_message_stores_it_and_tells_the_page_to_empty_the_chat_box() {
    let app = app_with_plan();
    let served = serve(app.clone()).await;
    let response = reqwest::Client::new()
        .post(served.url("/plans/ship/messages"))
        .json(&serde_json::json!({"chatText": "use postgres", "chatNode": "build"}))
        .send()
        .await
        .expect("post");
    assert_eq!(response.status(), 200);
    let body = response.text().await.expect("body");
    assert!(body.contains("datastar-patch-signals"), "{body}");
    assert!(body.contains(r#""chatText":"""#) && body.contains(r#""chatReply":0"#), "{body}");
    let messages = app.get_plan("ship").expect("plan").messages;
    assert_eq!((messages.len(), messages[0].text.as_str()), (1, "use postgres"));
    assert_eq!(messages[0].node.as_ref().map(PlanNodeId::as_str), Some("build"));

    let empty = reqwest::Client::new()
        .post(served.url("/plans/ship/messages"))
        .json(&serde_json::json!({"chatText": "  ", "chatNode": ""}))
        .send()
        .await
        .expect("post");
    assert_eq!(empty.status(), 400, "an empty message is refused and not stored");
    assert_eq!(app.get_plan("ship").expect("plan").messages.len(), 1);
}

#[tokio::test]
async fn test_chat_form_leaves_clearing_the_box_to_the_server() {
    let served = serve(app_with_plan()).await;
    let html = get(&served, "/plans/ship").await.text().await.expect("body");
    let form = html.split(r#"id="chat-form""#).nth(1).and_then(|rest| rest.split('>').next()).expect("form tag");
    assert!(form.contains("@post(") && !form.contains("= ''"), "{form}");
}

/// Plan `fork`: start -> d; d -pg-> x; d -sqlite-> y; x -> complete; y -> complete.
fn app_with_decision() -> std::sync::Arc<cel_app::LiveApp> {
    let app = app_with_base();
    app.create_plan("fork", "Fork", "").expect("plan");
    let option =
        |id: &str| cel_core::DecisionOption { id: pid(id), label: id.to_uppercase(), description: String::new() };
    let task = |id: &str| PlanOp::AddNode { id: pid(id), title: id.to_owned(), notes: String::new() };
    app.apply_plan_ops(
        "fork",
        &[
            task("x"),
            task("y"),
            PlanOp::AddDecision {
                id: pid("d"),
                question: "Which store?".to_owned(),
                notes: String::new(),
                options: vec![option("pg"), option("sqlite")],
            },
            PlanOp::RemoveEdge { from: pid("start"), to: pid("complete") },
            PlanOp::AddEdge { from: pid("start"), to: pid("d") },
            PlanOp::AddBranch { decision: pid("d"), option: pid("pg"), to: pid("x") },
            PlanOp::AddBranch { decision: pid("d"), option: pid("sqlite"), to: pid("y") },
            PlanOp::AddEdge { from: pid("x"), to: pid("complete") },
            PlanOp::AddEdge { from: pid("y"), to: pid("complete") },
        ],
    )
    .expect("fork");
    app
}

async fn decide(served: &Served, path: &str) -> reqwest::Response {
    reqwest::Client::new().post(served.url(path)).send().await.expect("post")
}

#[tokio::test]
async fn test_picking_an_option_takes_the_decision_skips_the_rest_and_tells_the_agent() {
    let app = app_with_decision();
    let served = serve(app.clone()).await;
    let page = get(&served, "/plans/fork").await.text().await.expect("body");
    assert!(page.contains("/plans/fork/nodes/d/decide/sqlite"), "{page}");

    let response = decide(&served, "/plans/fork/nodes/d/decide/sqlite").await;
    assert_eq!(response.status(), 200);
    let plan = app.get_plan("fork").expect("plan");
    let status = |id: &str| plan.node(&pid(id)).map(|n| n.status);
    assert_eq!(status("d"), Some(PlanStatus::Done));
    assert_eq!(status("x"), Some(PlanStatus::Skipped));
    assert_eq!(status("y"), Some(PlanStatus::Proposed));
    assert_eq!(plan.messages.len(), 1, "the agent finds the pick in its chat");
    assert_eq!(plan.messages[0].text, "I chose \"SQLITE\" for: Which store?");

    let page = get(&served, "/plans/fork").await.text().await.expect("body");
    assert!(page.contains("pn task skipped") && page.contains("edge chosen"), "{page}");
    assert!(!page.contains("/decide/sqlite"), "a taken decision offers no buttons");
}

#[tokio::test]
async fn test_a_decision_is_taken_once_and_bad_picks_are_refused_in_the_envelope() {
    let app = app_with_decision();
    let served = serve(app.clone()).await;
    for (path, status, code) in [
        ("/plans/nope/nodes/d/decide/pg", 404, "unknown_plan"),
        ("/plans/fork/nodes/d/decide/zzz", 400, "invalid_decision"),
        ("/plans/fork/nodes/x/decide/pg", 400, "invalid_decision"),
        ("/plans/fork/nodes/ghost/decide/pg", 400, "invalid_decision"),
        ("/plans/fork/nodes/BAD!/decide/pg", 400, "invalid_signals"),
    ] {
        let response = decide(&served, path).await;
        assert_eq!(response.status(), status, "{path}");
        assert_eq!(response.json::<Value>().await.expect("json")["error"]["code"], code, "{path}");
    }
    assert!(app.get_plan("fork").expect("plan").messages.is_empty(), "refused picks leave no trace");

    assert_eq!(decide(&served, "/plans/fork/nodes/d/decide/pg").await.status(), 200);
    let again = decide(&served, "/plans/fork/nodes/d/decide/sqlite").await;
    assert_eq!(again.status(), 409);
    assert_eq!(again.json::<Value>().await.expect("json")["error"]["code"], "decision_taken");
    assert_eq!(app.get_plan("fork").expect("plan").messages.len(), 1);
}

#[tokio::test]
async fn test_plan_stream_redraws_when_a_decision_is_taken() {
    let app = app_with_decision();
    let served = serve(app.clone()).await;
    let mut sse = open_plan_stream(&served, "fork").await;
    let first = sse.until("plan-root").await;
    assert!(first.contains("pn decision proposed"), "{first}");
    assert_eq!(decide(&served, "/plans/fork/nodes/d/decide/pg").await.status(), 200);
    let patched = sse.until("pn task skipped").await;
    assert!(patched.contains("event: datastar-patch-elements") && patched.contains("Decided"), "{patched}");
}

#[tokio::test]
async fn test_a_reply_goes_to_its_own_conversation_and_aims_the_box_at_the_question_left() {
    let app = app_with_plan();
    let served = serve(app.clone()).await;
    let ask = |node: &str| PlanOp::Block { id: pid(node), question: format!("what about {node}?") };
    app.apply_plan_ops("ship", &[ask("build"), ask("complete")]).expect("ask");
    let send = |reply: u64| {
        reqwest::Client::new()
            .post(served.url("/plans/ship/messages"))
            .json(&serde_json::json!({"chatText": "yes", "chatNode": "", "chatReply": reply}))
            .send()
    };
    let general = send(0).await.expect("post").text().await.expect("body");
    assert!(general.contains(r#""chatReply":0"#), "two questions are open, so neither is assumed: {general}");
    assert_eq!(app.get_plan("ship").expect("plan").blocked().len(), 2, "said to nobody in particular");

    let body = send(1).await.expect("post").text().await.expect("body");
    assert!(body.contains(r#""chatReply":2"#) && body.contains("what about complete?"), "{body}");
    let plan = app.get_plan("ship").expect("plan");
    assert_eq!(plan.messages.last().and_then(|m| m.reply_to), Some(1));
    assert_eq!(plan.blocked().iter().map(|n| n.id.as_str()).collect::<Vec<_>>(), ["complete"]);
    assert_eq!(send(99).await.expect("post").status(), 404, "a message that is not there");
}

#[tokio::test]
async fn test_a_diagram_link_finds_the_element_wherever_it_is_now() {
    let app = app_with_base();
    let served = serve(app.clone()).await;
    let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().expect("client");
    let goes_to = async |path: &str| {
        let response = client.get(served.url(path)).send().await.expect("get");
        assert!(response.status().is_redirection(), "{path}: {}", response.status());
        response.headers()["location"].to_str().expect("text").to_owned()
    };
    let base = app.base();
    let inner = base.nodes.values().find(|n| n.parent_id.is_some()).expect("a nested node");
    let parent = inner.parent_id.as_ref().expect("parent");
    let link = goes_to(&format!("/open/{}?layer=merged-long-ago", inner.id)).await;
    assert_eq!(link, format!("/node/{parent}?select={}", inner.id));
    let page = get(&served, &link).await.text().await.expect("page");
    assert!(page.contains(&format!("&quot;selected&quot;:&quot;node:{}&quot;", inner.id)), "the box is picked out");
    assert_eq!(goes_to("/open/ghost").await, "/");

    app.create_layer("feat/new").expect("layer");
    let mut added = inner.clone();
    added.id = cel_core::Id::new("fresh").expect("id");
    app.apply_ops("feat/new", &[cel_core::Op::AddNode { node: added }]).expect("add");
    let on_layer = format!("/node/{parent}?layer=feat%2Fnew&select=fresh");
    assert_eq!(goes_to("/open/fresh").await, on_layer, "found on the layer that adds it");
    let page = get(&served, &on_layer).await.text().await.expect("page");
    assert!(page.contains("&quot;layers&quot;:[&quot;feat/new&quot;]"), "with that layer on");
}
