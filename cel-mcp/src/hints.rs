use cel_app::PlanTreeChild;
use cel_core::{Plan, PlanNodeKind, PlanStatus};

/// Next-step nudges for a plan reply: pure, so every rule is a table row in the tests.
/// `active_layer` is the session's active layer, if any; `children` are the plans linked to the
/// plan's nodes.
pub fn plan_hints(plan: &Plan, active_layer: Option<&str>, children: &[PlanTreeChild]) -> Vec<String> {
    let mut hints = Vec::new();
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
            "{unread} unread message(s) from the person watching this plan: read and answer them with plan_chat"
        ));
    }
    for node in plan.blocked() {
        hints.push(format!(
            "node {id} is blocked on the person: call plan_chat with wait_seconds until they answer, then set_status it to proposed and plan_start it",
            id = node.id
        ));
    }
    for node in plan.nodes.iter().filter(|n| n.status == PlanStatus::Done && n.layer_link.is_none()) {
        if node.kind == PlanNodeKind::Task {
            hints.push(format!(
                "node {id} is done but has no layer link: its work is missing from the diagrams; model it with apply_ops and link_layer",
                id = node.id
            ));
        }
    }
    for node in plan.nodes.iter().filter(|n| n.status == PlanStatus::InProgress && n.layer_link.is_none()) {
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

#[cfg(test)]
mod tests {
    use cel_core::{LayerLink, PlanNodeId, PlanOp};

    use super::*;

    fn id(raw: &str) -> PlanNodeId {
        PlanNodeId::new(raw).expect("id")
    }

    /// start -> a -> b -> complete, with the given ops applied on top.
    fn chain(ops: Vec<PlanOp>) -> Plan {
        let mut all = vec![
            PlanOp::AddNode { id: id("a"), title: "A".into(), notes: String::new() },
            PlanOp::AddNode { id: id("b"), title: "B".into(), notes: String::new() },
            PlanOp::AddEdge { from: id("start"), to: id("a") },
            PlanOp::AddEdge { from: id("a"), to: id("b") },
            PlanOp::AddEdge { from: id("b"), to: id("complete") },
        ];
        all.extend(ops);
        Plan::new("p", "P").expect("plan").apply(&all).expect("apply")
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
                Plan::new("p", "P").expect("plan"),
                None,
                vec!["every predecessor of complete is done: plan_done complete"],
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
                    "node a is blocked on the person: call plan_chat with wait_seconds until they answer, then set_status it to proposed and plan_start it",
                ],
            ),
            (
                "unread chat",
                chain(vec![]).post(cel_core::Author::User, None, "hi", 1).expect("post"),
                None,
                vec![
                    "1 unread message(s) from the person watching this plan: read and answer them with plan_chat",
                    "no task started: plan_start one of the ready nodes: a",
                ],
            ),
        ];
        for (name, plan, layer, want) in cases {
            assert_eq!(plan_hints(&plan, layer, &[]), want, "{name}");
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
            plan_hints(&started(), None, &[child(false, 1)]),
            "node a has a child plan, kid (1/3 done): work it with get_plan kid",
        );
        layered(
            plan_hints(&started(), None, &[child(true, 3)]),
            "child plan kid is complete: plan_done a is now allowed",
        );
        assert_eq!(
            plan_hints(&chain(vec![]), None, &[child(false, 0)]),
            ["no task started: plan_start one of the ready nodes: a"],
            "a child plan says nothing until its node is started"
        );
    }
}
