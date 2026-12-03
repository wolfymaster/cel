mod common;

use std::sync::Arc;

use cel_app::LiveApp;
use cel_core::{PlanNodeId, PlanOp, PlanStatus, ReleaseOp};
use common::*;
use serde_json::Value;

fn pid(raw: &str) -> PlanNodeId {
    PlanNodeId::new(raw).expect("plan node id")
}

fn add_task(app: &LiveApp, plan: &str) {
    app.apply_plan_ops(
        plan,
        &[
            PlanOp::AddNode { id: pid("build"), title: "Build".to_owned(), notes: String::new() },
            PlanOp::RemoveEdge { from: pid("start"), to: pid("complete") },
            PlanOp::AddEdge { from: pid("start"), to: pid("build") },
            PlanOp::AddEdge { from: pid("build"), to: pid("complete") },
        ],
    )
    .expect("task");
}

fn finish(app: &LiveApp, plan: &str) {
    let set = |id: &str, status| PlanOp::SetStatus { id: pid(id), status };
    app.apply_plan_ops(
        plan,
        &[set("build", PlanStatus::InProgress), set("build", PlanStatus::Done), set("complete", PlanStatus::Done)],
    )
    .expect("finish");
}

/// Release `v1 <b>` with the plans `api` and `ui` (which needs `api`), plus a loose plan.
fn app_with_release() -> Arc<LiveApp> {
    let app = app_with_base();
    app.create_release("v1", "Version <b>one</b>", "The first cut").expect("release");
    for (name, title) in [("api", "API"), ("ui", "UI")] {
        app.create_release_plan("v1", name, title, "").expect("plan");
        add_task(&app, name);
    }
    app.update_release("v1", &[ReleaseOp::AddNeed { plan: "ui".into(), needs: "api".into() }]).expect("need");
    app.create_plan("loose", "Loose plan", "").expect("plan");
    app
}

async fn get(served: &Served, path: &str) -> reqwest::Response {
    reqwest::get(served.url(path)).await.expect("request")
}

async fn ship(served: &Served, name: &str) -> reqwest::Response {
    reqwest::Client::new().post(served.url(&format!("/releases/{name}/ship"))).send().await.expect("request")
}

#[tokio::test]
async fn test_board_lists_releases_their_plans_and_the_unassigned() {
    let served = serve(app_with_release()).await;
    let response = get(&served, "/releases").await;
    assert_eq!(response.status(), 200);
    let html = response.text().await.expect("body");
    assert!(html.contains(r#"href="/releases/v1""#) && html.contains("Version &lt;b&gt;one&lt;/b&gt;"), "{html}");
    assert!(!html.contains("<b>one"), "release text is escaped");
    assert!(html.find(r#"href="/plans/api""#) < html.find(r#"href="/plans/ui""#), "api is needed first: {html}");
    assert!(html.contains("Unassigned plans") && html.contains("Loose plan"), "{html}");
    assert!(html.contains("0 of 2 tasks done") && html.contains("planned"));
    assert!(html.contains(r#"href="/releases""#) && html.contains("/releases/stream"));
}

#[tokio::test]
async fn test_board_is_friendly_when_empty_and_filters_shipped_releases() {
    let served = serve(app_with_base()).await;
    let html = get(&served, "/releases").await.text().await.expect("body");
    assert!(html.contains("No releases yet"), "{html}");

    let app = app_with_base();
    app.create_release("old", "Old one", "").expect("release");
    app.create_release_plan("old", "p", "P", "").expect("plan");
    add_task(&app, "p");
    finish(&app, "p");
    app.ship_release("old").expect("ship");
    let served = serve(app).await;
    let active = get(&served, "/releases").await.text().await.expect("body");
    assert!(!active.contains("Old one"), "shipped releases are off the default board: {active}");
    let shipped = get(&served, "/releases?show=shipped").await.text().await.expect("body");
    assert!(shipped.contains("Old one") && shipped.contains("shipped"), "{shipped}");
    assert_eq!(get(&served, "/releases?show=nonsense").await.status(), 400);
}

#[tokio::test]
async fn test_release_page_draws_the_plans_as_a_graph_with_their_needs() {
    let served = serve(app_with_release()).await;
    let response = get(&served, "/releases/v1").await;
    assert_eq!(response.status(), 200);
    let html = response.text().await.expect("body");
    assert!(html.contains("release-root") && html.contains("/releases/v1/stream"), "{html}");
    assert!(html.contains(r#"id="pn-p-api" class="pn task proposed ready""#), "api can start: {html}");
    assert!(
        html.contains(r#"id="pn-p-ui" class="pn task proposed""#)
            && !html.contains(r#"pn-p-ui" class="pn task proposed ready"#)
    );
    assert!(html.contains(r#"href="/plans/api""#), "the inspector links to the plan");
    assert!(html.contains("Ships once every plan is complete") && !html.contains("ship-release"), "{html}");
}

#[tokio::test]
async fn test_unknown_release_is_a_404_and_a_bad_name_a_400() {
    let served = serve(app_with_base()).await;
    for path in ["/releases/nope", "/releases/nope/stream"] {
        let response = get(&served, path).await;
        assert_eq!(response.status(), 404, "{path}");
        assert_eq!(response.json::<Value>().await.expect("json")["error"]["code"], "unknown_release");
    }
    assert_eq!(get(&served, "/releases/bad%20name").await.status(), 400);
    assert_eq!(ship(&served, "nope").await.status(), 404);
}

#[tokio::test]
async fn test_shipping_needs_a_ready_release_and_changes_nothing_otherwise() {
    let app = app_with_release();
    let served = serve(app.clone()).await;
    let refused = ship(&served, "v1").await;
    assert_eq!(refused.status(), 409);
    assert_eq!(refused.json::<Value>().await.expect("json")["error"]["code"], "release_not_ready");
    assert!(app.get_release("v1").expect("release").release.shipped_at.is_none());

    finish(&app, "api");
    finish(&app, "ui");
    let html = get(&served, "/releases/v1").await.text().await.expect("body");
    assert!(html.contains(r#"id="ship-release""#) && html.contains("@post(&#39;/releases/v1/ship&#39;)"), "{html}");

    assert_eq!(ship(&served, "v1").await.status(), 200);
    assert!(app.get_release("v1").expect("release").release.shipped_at.is_some());
    let again = ship(&served, "v1").await;
    assert_eq!(again.status(), 409);
    assert_eq!(again.json::<Value>().await.expect("json")["error"]["code"], "release_shipped");
    let page = get(&served, "/releases/v1").await.text().await.expect("body");
    assert!(page.contains("Shipped") && page.contains("data-at=") && !page.contains("ship-release"), "{page}");
}

#[tokio::test]
async fn test_plan_pages_name_their_release() {
    let served = serve(app_with_release()).await;
    let html = get(&served, "/plans/api").await.text().await.expect("body");
    assert!(html.contains(r#"Release: <a href="/releases/v1">v1</a>"#), "{html}");
    let list = get(&served, "/plans").await.text().await.expect("body");
    assert!(list.contains("release v1"), "{list}");
    let loose = get(&served, "/plans/loose").await.text().await.expect("body");
    assert!(!loose.contains("Release:"));
}

#[tokio::test]
async fn test_release_stream_rerenders_on_plan_and_release_changes() {
    let app = app_with_release();
    let served = serve(app.clone()).await;
    let mut sse = SseReader::open_path(&served, "/releases/v1/stream").await;
    let first = sse.until("release-root").await;
    assert!(first.contains("0 of 2 tasks done"), "{first}");

    app.apply_plan_ops("api", &[PlanOp::SetStatus { id: pid("build"), status: PlanStatus::InProgress }]).expect("go");
    let patched = sse.until("pn task in-progress").await;
    assert!(patched.contains("event: datastar-patch-elements"), "{patched}");

    app.update_release("v1", &[ReleaseOp::SetDescription { description: "new words".to_owned() }]).expect("edit");
    assert!(sse.until("new words").await.contains("release-root"));
}

#[tokio::test]
async fn test_board_stream_follows_new_releases() {
    let app = app_with_release();
    let served = serve(app.clone()).await;
    let mut sse = SseReader::open_path(&served, "/releases/stream").await;
    sse.until("releases-root").await;
    app.create_release("v2", "Second", "").expect("release");
    assert!(sse.until("Second").await.contains("releases-root"));
}

#[tokio::test]
async fn test_release_stream_says_so_when_the_release_is_deleted() {
    let app = app_with_base();
    app.create_release("gone", "Gone soon", "").expect("release");
    let served = serve(app.clone()).await;
    let mut sse = SseReader::open_path(&served, "/releases/gone/stream").await;
    sse.until("release-root").await;
    app.delete_release("gone").expect("delete");
    assert!(sse.until("Release deleted").await.contains("release-root"));
}
