use cel_core::{Plan, PlanNodeKind, PlanStatus};

/// Next-step nudges for a plan reply: pure, so every rule is a table row in the tests.
/// `active_layer` is the session's active layer, if any.
pub fn plan_hints(plan: &Plan, active_layer: Option<&str>) -> Vec<String> {
    let mut hints = Vec::new();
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
                vec!["every predecessor of complete is done: plan_done complete"],
            ),
        ];
        for (name, plan, layer, want) in cases {
            assert_eq!(plan_hints(&plan, layer), want, "{name}");
        }
    }
}
