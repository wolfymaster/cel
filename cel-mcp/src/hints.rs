use std::collections::BTreeMap;

use cel_app::{PlanTreeChild, ReleaseView};
use cel_core::{Adr, Id, Plan, PlanNodeKind, PlanStatus, ReleaseStatus, current_adrs};

/// Next-step nudges for a plan reply: pure, so every rule is a table row in the tests.
/// `active_layer` is the session's active layer, if any; `children` are the plans linked to the
/// plan's nodes; `top_level` is false for a plan nested under a step of another plan, which ships
/// with its parent's release.
/// `adrs` are the base's architecture decision records.
pub fn plan_hints(
    plan: &Plan,
    active_layer: Option<&str>,
    children: &[PlanTreeChild],
    top_level: bool,
    adrs: &BTreeMap<Id, Adr>,
) -> Vec<String> {
    let mut hints = Vec::new();
    if top_level && plan.release.is_none() {
        hints.push("plan has no release: create_release, then update_plan set_release".to_owned());
    }
    for child in children {
        let started = plan.node(&child.node_id).is_some_and(|node| node.status == PlanStatus::InProgress);
        if !started {
            continue;
        }
        hints.push(if child.plan.complete {
            format!(
                "child plan {name} is complete: plan_done {node} is now allowed",
                name = child.plan.name,
                node = child.node_id
            )
        } else {
            format!(
                "node {node} has a child plan, {name} ({done}/{total} done): work it with get_plan {name}",
                node = child.node_id,
                name = child.plan.name,
                done = child.plan.done,
                total = child.plan.total
            )
        });
    }
    let unread = plan.unread_for_agent().len();
    if unread > 0 {
        hints.push(format!(
            "{unread} unread message(s) from the person watching this plan: read them with plan_chat, answer, and pass its confirm back"
        ));
    }
    for node in plan.blocked() {
        hints.push(if node.kind == PlanNodeKind::Decision {
            format!(
                "decision {id} is waiting on the person: call plan_chat with wait_seconds and do not decide for them; their pick takes the decision and arrives in your inbox, and an answer in words that names an option is yours to take with the decide op",
                id = node.id
            )
        } else {
            format!(
                "node {id} is blocked on the person: call plan_chat with wait_seconds until they answer, then plan_start it",
                id = node.id
            )
        });
    }
    for node in plan.ready().iter().filter(|n| n.kind == PlanNodeKind::Decision) {
        hints.push(format!(
            "decision {id} is ready: take it yourself with the decide op (pick an option and say why in the node notes), or ask the person: block {id} with a question and call plan_chat with wait_seconds; their pick decides it and arrives in your inbox",
            id = node.id
        ));
    }
    if !plan.is_complete() {
        for node in plan.nodes.iter().filter(|n| n.decision.is_some() && n.adrs.is_empty()) {
            hints.push(format!(
                "decision {id} was taken: if it settles how the system works from now on, record it with record_adr and link it with update_plan link_adr",
                id = node.id
            ));
        }
    }
    for node in plan.nodes.iter().filter(|n| !matches!(n.status, PlanStatus::Done | PlanStatus::Skipped)) {
        for adr in node.adrs.iter().filter(|id| adrs.get(*id).is_some_and(|adr| !adr.superseded_by.is_empty())) {
            let current: Vec<String> = current_adrs(adrs, adr).iter().map(ToString::to_string).collect();
            hints.push(format!(
                "node {id} follows {adr}, which is superseded: follow {current} instead and link_adr it",
                id = node.id,
                current = current.join(", ")
            ));
        }
    }
    for node in plan.nodes.iter().filter(|n| n.status == PlanStatus::Done && n.layer_link.is_none()) {
        if node.kind == PlanNodeKind::Task {
            hints.push(format!(
                "node {id} is done but has no layer link: its work is missing from the diagrams; model it with apply_ops and link_layer",
                id = node.id
            ));
        }
    }
    for node in plan
        .nodes
        .iter()
        .filter(|n| n.kind == PlanNodeKind::Task && n.status == PlanStatus::InProgress && n.layer_link.is_none())
    {
        hints.push(match active_layer {
            Some(layer) => format!(
                "node {id} has no layer: model its work on layer {layer} with apply_ops, then update_plan link_layer",
                id = node.id
            ),
            None => format!("node {id} has no layer: create_layer then update_plan link_layer", id = node.id),
        });
    }
    let ready_tasks: Vec<&str> =
        plan.ready().iter().filter(|n| n.kind == PlanNodeKind::Task).map(|n| n.id.as_str()).collect();
    let any_started = plan.nodes.iter().any(|n| n.status == PlanStatus::InProgress);
    if !any_started && !ready_tasks.is_empty() {
        hints.push(format!("no task started: plan_start one of the ready nodes: {}", ready_tasks.join(", ")));
    }
    if plan.ready().iter().any(|n| n.kind == PlanNodeKind::Complete) {
        hints.push("every predecessor of complete is done: plan_done complete".to_owned());
    }
    hints
}

/// Next-step nudges for a release reply. Shipping is a person's sign-off, so a ready release
/// only asks the agent to say so.
pub fn release_hints(view: &ReleaseView) -> Vec<String> {
    let mut hints = Vec::new();
    match view.status {
        ReleaseStatus::Shipped => return hints,
        ReleaseStatus::Ready => {
            hints.push("release is ready: tell the person, who signs it off (you cannot ship it)".to_owned());
        }
        ReleaseStatus::Planned | ReleaseStatus::InProgress => {}
    }
    if view.plans.is_empty() {
        hints.push("release has no plans: create_plan with release set to this release".to_owned());
    }
    for plan in view.plans.iter().filter(|p| !p.blocked.is_empty()) {
        hints.push(format!(
            "plan {name} is blocked on the person, so the release cannot be ready: see its get_plan hints",
            name = plan.name
        ));
    }
    hints
}

#[cfg(test)]
mod tests {
    use cel_app::PlanSummary;
    use cel_core::{LayerLink, PlanNodeId, PlanOp, Release};

    use super::*;

    fn id(raw: &str) -> PlanNodeId {
        PlanNodeId::new(raw).expect("id")
    }

    fn released(plan: Plan) -> Plan {
        plan.apply(&[PlanOp::SetRelease { release: Some("r".into()) }]).expect("release")
    }

    /// start -> a -> b -> complete, in release `r`, with the given ops applied on top.
    fn chain(ops: Vec<PlanOp>) -> Plan {
        let mut all = vec![
            PlanOp::SetRelease { release: Some("r".into()) },
            PlanOp::AddNode { id: id("a"), title: "A".into(), notes: String::new() },
            PlanOp::AddNode { id: id("b"), title: "B".into(), notes: String::new() },
            PlanOp::AddEdge { from: id("start"), to: id("a") },
            PlanOp::AddEdge { from: id("a"), to: id("b") },
            PlanOp::AddEdge { from: id("b"), to: id("complete") },
        ];
        all.extend(ops);
        Plan::new("p", "P").expect("plan").apply(&all).expect("apply")
    }

    /// start -> d; d -a-> x; d -b-> y; x -> complete; y -> complete, with `ops` applied on top.
    fn forked(ops: Vec<PlanOp>) -> Plan {
        let option =
            |o: &str| cel_core::DecisionOption { id: id(o), label: o.to_uppercase(), description: String::new() };
        let mut all = vec![
            PlanOp::AddNode { id: id("x"), title: "X".into(), notes: String::new() },
            PlanOp::AddNode { id: id("y"), title: "Y".into(), notes: String::new() },
            PlanOp::AddDecision {
                id: id("d"),
                question: "Which?".into(),
                notes: String::new(),
                options: vec![option("a"), option("b")],
            },
            PlanOp::RemoveEdge { from: id("start"), to: id("complete") },
            PlanOp::AddEdge { from: id("start"), to: id("d") },
            PlanOp::AddBranch { decision: id("d"), option: id("a"), to: id("x") },
            PlanOp::AddBranch { decision: id("d"), option: id("b"), to: id("y") },
            PlanOp::AddEdge { from: id("x"), to: id("complete") },
            PlanOp::AddEdge { from: id("y"), to: id("complete") },
        ];
        all.extend(ops);
        released(Plan::new("p", "P").expect("plan").apply(&all).expect("apply"))
    }

    fn set(node: &str, status: PlanStatus) -> PlanOp {
        PlanOp::SetStatus { id: id(node), status }
    }

    #[test]
    fn test_plan_hints_table() {
        let link = LayerLink { layer: "l".into(), node: cel_core::Id::new("n").expect("node id") };
        let linked = vec![set("a", PlanStatus::InProgress)];
        let cases: Vec<(&str, Plan, Option<&str>, Vec<&str>)> = vec![
            (
                "empty plan",
                released(Plan::new("p", "P").expect("plan")),
                None,
                vec!["every predecessor of complete is done: plan_done complete"],
            ),
            (
                "no release",
                Plan::new("p", "P").expect("plan"),
                None,
                vec![
                    "plan has no release: create_release, then update_plan set_release",
                    "every predecessor of complete is done: plan_done complete",
                ],
            ),
            (
                "ready task, none started",
                chain(vec![]),
                None,
                vec!["no task started: plan_start one of the ready nodes: a"],
            ),
            (
                "started without layer, no session layer",
                chain(linked.clone()),
                None,
                vec!["node a has no layer: create_layer then update_plan link_layer"],
            ),
            (
                "started without layer, active layer",
                chain(linked.clone()),
                Some("work"),
                vec!["node a has no layer: model its work on layer work with apply_ops, then update_plan link_layer"],
            ),
            (
                "started with layer",
                chain([linked.clone(), vec![PlanOp::LinkLayer { id: id("a"), link: Some(link) }]].concat()),
                None,
                vec![],
            ),
            (
                "all tasks done",
                chain(vec![
                    set("a", PlanStatus::InProgress),
                    set("a", PlanStatus::Done),
                    set("b", PlanStatus::InProgress),
                    set("b", PlanStatus::Done),
                ]),
                None,
                vec![
                    "node a is done but has no layer link: its work is missing from the diagrams; model it with apply_ops and link_layer",
                    "node b is done but has no layer link: its work is missing from the diagrams; model it with apply_ops and link_layer",
                    "every predecessor of complete is done: plan_done complete",
                ],
            ),
            (
                "blocked on the person",
                chain(vec![PlanOp::Block { id: id("a"), question: "which?".into() }]),
                None,
                vec![
                    "node a is blocked on the person: call plan_chat with wait_seconds until they answer, then plan_start it",
                ],
            ),
            (
                "ready decision",
                forked(vec![]),
                None,
                vec![
                    "decision d is ready: take it yourself with the decide op (pick an option and say why in the node notes), or ask the person: block d with a question and call plan_chat with wait_seconds; their pick decides it and arrives in your inbox",
                ],
            ),
            (
                "blocked decision",
                forked(vec![PlanOp::Block { id: id("d"), question: "which?".into() }]),
                None,
                vec![
                    "decision d is waiting on the person: call plan_chat with wait_seconds and do not decide for them; their pick takes the decision and arrives in your inbox, and an answer in words that names an option is yours to take with the decide op",
                ],
            ),
            (
                "decided: the skipped branch needs no hint",
                forked(vec![PlanOp::Decide { id: id("d"), option: id("a") }]),
                None,
                vec![
                    "decision d was taken: if it settles how the system works from now on, record it with record_adr and link it with update_plan link_adr",
                    "no task started: plan_start one of the ready nodes: x",
                ],
            ),
            (
                "unread chat",
                chain(vec![])
                    .post(&cel_core::NewMessage::new(cel_core::Author::User, cel_core::Topic::General, "hi"), 1)
                    .expect("post"),
                None,
                vec![
                    "1 unread message(s) from the person watching this plan: read them with plan_chat, answer, and pass its confirm back",
                    "no task started: plan_start one of the ready nodes: a",
                ],
            ),
        ];
        for (name, plan, layer, want) in cases {
            assert_eq!(plan_hints(&plan, layer, &[], true, &BTreeMap::new()), want, "{name}");
        }
    }

    #[test]
    fn test_a_step_that_follows_a_superseded_record_is_sent_to_the_current_one() {
        let new = |title: &str, supersedes: Vec<Id>| -> cel_core::NewAdr {
            serde_json::from_value(serde_json::json!({
                "title": title, "decision": "d", "reasoning": "r", "supersedes": supersedes
            }))
            .expect("record")
        };
        let add = |model: &cel_core::Model, adr: cel_core::NewAdr| {
            let (_, ops) = adr.to_ops(model, 0, &cel_core::IdRules::default()).expect("ops");
            cel_core::apply_ops(model, &ops).expect("apply")
        };
        let old = Id::new("adr-old").expect("id");
        let model = add(&add(&cel_core::Model::new(), new("Old", vec![])), new("New", vec![old.clone()]));
        let plan = chain(vec![PlanOp::LinkAdr { id: id("b"), adr: old }]);
        let hints = plan_hints(&plan, None, &[], true, &cel_core::adrs(&model.nodes, &model.edges));
        assert_eq!(hints[0], "node b follows adr-old, which is superseded: follow adr-new instead and link_adr it");
    }

    #[test]
    fn test_a_nested_plan_needs_no_release_of_its_own() {
        let plan = Plan::new("p", "P").expect("plan");
        assert_eq!(
            plan_hints(&plan, None, &[], false, &BTreeMap::new()),
            ["every predecessor of complete is done: plan_done complete"]
        );
    }

    fn view(status: ReleaseStatus, plans: Vec<PlanSummary>) -> ReleaseView {
        ReleaseView { release: Release::new("r", "R").expect("release"), status, plans, done: 0, total: 0 }
    }

    fn summary(name: &str, blocked: bool) -> PlanSummary {
        PlanSummary {
            name: name.into(),
            title: name.into(),
            done: 0,
            total: 1,
            parent: None,
            complete: false,
            blocked: if blocked {
                vec![cel_app::BlockedNode { node: id("a"), title: "A".into(), question: "q".into() }]
            } else {
                Vec::new()
            },
            unread: 0,
            release: Some("r".into()),
        }
    }

    #[test]
    fn test_release_hints_table() {
        let cases = vec![
            (
                "empty",
                view(ReleaseStatus::Planned, vec![]),
                vec!["release has no plans: create_plan with release set to this release"],
            ),
            (
                "ready",
                view(ReleaseStatus::Ready, vec![summary("a", false)]),
                vec!["release is ready: tell the person, who signs it off (you cannot ship it)"],
            ),
            (
                "blocked",
                view(ReleaseStatus::InProgress, vec![summary("a", true), summary("b", false)]),
                vec!["plan a is blocked on the person, so the release cannot be ready: see its get_plan hints"],
            ),
            ("shipped", view(ReleaseStatus::Shipped, vec![]), vec![]),
        ];
        for (name, view, want) in cases {
            assert_eq!(release_hints(&view), want, "{name}");
        }
    }

    #[test]
    fn test_plan_hints_for_child_plans() {
        let child = |complete: bool, done: usize| PlanTreeChild {
            node_id: id("a"),
            plan: cel_app::PlanTree {
                name: "kid".into(),
                title: "Kid".into(),
                done,
                total: 3,
                complete,
                children: Vec::new(),
            },
        };
        let started = || chain(vec![set("a", PlanStatus::InProgress)]);
        let layered = |hints: Vec<String>, extra: &str| {
            assert_eq!(hints, [extra, "node a has no layer: create_layer then update_plan link_layer"]);
        };
        layered(
            plan_hints(&started(), None, &[child(false, 1)], true, &BTreeMap::new()),
            "node a has a child plan, kid (1/3 done): work it with get_plan kid",
        );
        layered(
            plan_hints(&started(), None, &[child(true, 3)], true, &BTreeMap::new()),
            "child plan kid is complete: plan_done a is now allowed",
        );
        assert_eq!(
            plan_hints(&chain(vec![]), None, &[child(false, 0)], true, &BTreeMap::new()),
            ["no task started: plan_start one of the ready nodes: a"],
            "a child plan says nothing until its node is started"
        );
    }
}
