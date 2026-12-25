//! Combining two versions of one plan, or of one release, that both sides changed.
//!
//! Each field of each step is merged on its own, lists are merged as sets, and chat lines are
//! combined. The merge is all or nothing: when anything was changed to two different values, or the
//! combined plan would break the rules every plan keeps, neither side is touched and every clash is
//! named.

use std::collections::{BTreeMap, BTreeSet};
use std::iter::Peekable;
use std::vec::IntoIter;

use cel_core::{Author, MAX_MESSAGES, Plan, PlanMessage, PlanNode, PlanNodeId, PlanStatus, Release};

use crate::narration::three_way;

/// What clashed, each a phrase that finishes "both sides changed ...".
type Clashes = Vec<String>;

/// `ours` and `theirs` in one plan. `base` is the version both moved on from.
pub(crate) fn merge_plans(base: &Plan, ours: &Plan, theirs: &Plan) -> Result<Plan, String> {
    let mut clashes = Clashes::new();
    let (messages, agent_read) = merge_chat(base, ours, theirs);
    let merged = Plan {
        name: ours.name.clone(),
        title: pick(&mut clashes, "the title", &base.title, &ours.title, &theirs.title),
        description: pick(&mut clashes, "the description", &base.description, &ours.description, &theirs.description),
        nodes: merge_nodes(&mut clashes, base, ours, theirs),
        edges: merge_set(&base.edges, &ours.edges, &theirs.edges),
        messages,
        release: pick(&mut clashes, "the release", &base.release, &ours.release, &theirs.release),
        agent_read,
    }
    .settled();
    settle(clashes, merged, |plan| plan.validate().map_err(|e| e.to_string()))
}

/// `ours` and `theirs` in one release. `base` is the version both moved on from.
pub(crate) fn merge_releases(base: &Release, ours: &Release, theirs: &Release) -> Result<Release, String> {
    if ours.shipped_at != theirs.shipped_at {
        // What was signed off is the release as it was, so nothing is added to it afterwards.
        return Err("one side shipped the release as the other changed it".to_owned());
    }
    let mut clashes = Clashes::new();
    let merged = Release {
        name: ours.name.clone(),
        title: pick(&mut clashes, "the title", &base.title, &ours.title, &theirs.title),
        description: pick(&mut clashes, "the description", &base.description, &ours.description, &theirs.description),
        layer: pick(&mut clashes, "the layer", &base.layer, &ours.layer, &theirs.layer),
        needs: merge_set(&base.needs, &ours.needs, &theirs.needs),
        shipped_at: ours.shipped_at,
    };
    settle(clashes, merged, |release| release.validate().map_err(|e| e.to_string()))
}

fn settle<T>(clashes: Clashes, merged: T, validate: impl Fn(&T) -> Result<(), String>) -> Result<T, String> {
    if !clashes.is_empty() {
        return Err(format!("both sides changed {}", clashes.join(", ")));
    }
    validate(&merged).map_err(|e| format!("the changes do not fit together: {e}"))?;
    Ok(merged)
}

/// The value one side changed, or ours with a clash noted when both changed it differently.
fn pick<T: Clone + PartialEq>(clashes: &mut Clashes, what: &str, base: &T, ours: &T, theirs: &T) -> T {
    three_way(Some(base), ours, theirs)
        .unwrap_or_else(|| {
            clashes.push(what.to_owned());
            ours
        })
        .clone()
}

/// What `theirs` holds without what we removed, then what we added.
fn merge_set<T: Clone + PartialEq>(base: &[T], ours: &[T], theirs: &[T]) -> Vec<T> {
    let kept = theirs.iter().filter(|item| ours.contains(item) || !base.contains(item));
    let added = ours.iter().filter(|item| !theirs.contains(item) && !base.contains(item));
    kept.chain(added).cloned().collect()
}

fn merge_nodes(clashes: &mut Clashes, base: &Plan, ours: &Plan, theirs: &Plan) -> Vec<PlanNode> {
    let added_here = ours.nodes.iter().filter(|node| theirs.node(&node.id).is_none());
    let mut merged = Vec::new();
    for node in theirs.nodes.iter().chain(added_here) {
        let id = &node.id;
        match (base.node(id), ours.node(id), theirs.node(id)) {
            (Some(base), Some(ours), Some(theirs)) => merged.push(merge_node(clashes, base, ours, theirs)),
            (None, Some(ours), Some(theirs)) if ours != theirs => {
                clashes.push(format!("step {id}, which each added on its own"));
            }
            (Some(base), None, Some(changed)) | (Some(base), Some(changed), None) => {
                if changed != base {
                    clashes.push(format!("step {id}, which one of them removed"));
                }
            }
            _ => merged.push(node.clone()),
        }
    }
    merged
}

fn merge_node(clashes: &mut Clashes, base: &PlanNode, ours: &PlanNode, theirs: &PlanNode) -> PlanNode {
    let id = &base.id;
    let progress = |node: &PlanNode| (node.status, node.blocker.clone(), node.decision.clone());
    let (status, blocker, decision) = match three_way(Some(&progress(base)), &progress(ours), &progress(theirs)) {
        Some(progress) => progress.clone(),
        None => further(ours, theirs).map(progress).unwrap_or_else(|| {
            clashes.push(format!("the status of step {id} (one to {}, one to {})", ours.status, theirs.status));
            progress(ours)
        }),
    };
    let field = |what: &str| format!("the {what} of step {id}");
    PlanNode {
        id: id.clone(),
        kind: pick(clashes, &field("kind"), &base.kind, &ours.kind, &theirs.kind),
        title: pick(clashes, &field("title"), &base.title, &ours.title, &theirs.title),
        status,
        notes: pick(clashes, &field("notes"), &base.notes, &ours.notes, &theirs.notes),
        refs: merge_set(&base.refs, &ours.refs, &theirs.refs),
        layer_link: pick(clashes, &field("layer link"), &base.layer_link, &ours.layer_link, &theirs.layer_link),
        adrs: merge_set(&base.adrs, &ours.adrs, &theirs.adrs),
        child_plan: pick(clashes, &field("child plan"), &base.child_plan, &ours.child_plan, &theirs.child_plan),
        blocker,
        options: pick(clashes, &field("options"), &base.options, &ours.options, &theirs.options),
        decision,
    }
}

/// The side whose step got further, when both moved it along the same way: a step one side started
/// and the other finished is finished.
fn further<'a>(ours: &'a PlanNode, theirs: &'a PlanNode) -> Option<&'a PlanNode> {
    let rank = |node: &PlanNode| match node.status {
        PlanStatus::Proposed => Some(0),
        PlanStatus::InProgress => Some(1),
        PlanStatus::Done => Some(2),
        PlanStatus::Blocked | PlanStatus::Skipped => None,
    };
    match (rank(ours)?, rank(theirs)?) {
        (a, b) if a > b => Some(ours),
        (a, b) if a < b => Some(theirs),
        // Two different options taken.
        _ => None,
    }
}

/// The chat with the lines of both sides, and how far the agent has read it.
///
/// When both sides wrote lines, they used the same ids for different ones. All of them then get ids
/// neither side has used, in the order they were written: an agent may still confirm or answer a
/// line by the id it was given, and that id must not mean another line by now.
fn merge_chat(base: &Plan, ours: &Plan, theirs: &Plan) -> (Vec<PlanMessage>, u64) {
    let last = |plan: &Plan| plan.messages.last().map_or(0, |message| message.id);
    let since = |plan: &Plan, id: u64| -> Vec<PlanMessage> {
        plan.messages.iter().filter(|message| message.id > id).cloned().collect()
    };
    // Lines both already have are shared even when the last match was not recorded.
    let mut shared = last(base);
    for (a, b) in since(ours, shared).iter().zip(&since(theirs, shared)) {
        if a != b {
            break;
        }
        shared = a.id;
    }
    let (new_ours, new_theirs) = (since(ours, shared), since(theirs, shared));
    let read = ours.agent_read.max(theirs.agent_read);
    if new_ours.is_empty() || new_theirs.is_empty() {
        let longer = if new_theirs.is_empty() { ours } else { theirs };
        // The read mark of the side without the new lines says nothing about them.
        return (longer.messages.clone(), longer.agent_read.max(read.min(shared)));
    }

    let mut messages: Vec<PlanMessage> = theirs.messages.iter().filter(|m| m.id <= shared).cloned().collect();
    let mut read: BTreeSet<u64> = messages.iter().map(|m| m.id).filter(|id| *id <= theirs.agent_read).collect();
    let mut placed: BTreeMap<LineKey, u64> = messages.iter().map(|m| (line_key(m), m.id)).collect();
    // Ours counts from the start: a plan merged before it was sent has its lines under ids of its own.
    let mut sides = [(ours, 0), (theirs, shared)].map(|(plan, after)| Side {
        lines: since(plan, after).into_iter().peekable(),
        agent_read: plan.agent_read,
        renamed: BTreeMap::new(),
    });
    let mut next_id = last(ours).max(last(theirs)) + 1;
    loop {
        let [here, there] = &mut sides;
        let side = match (here.lines.peek(), there.lines.peek()) {
            (Some(a), Some(b)) if line_key(a) > line_key(b) => there,
            (None, _) => there,
            (Some(_), _) => here,
        };
        let Some(line) = side.lines.next() else { break };
        let (old_id, key) = (line.id, line_key(&line));
        let id = match placed.get(&key) {
            Some(id) => *id,
            // Read by the agent, or it could not have left the chat of the other side.
            None if old_id <= shared && old_id <= last(base) => continue,
            None => {
                let reply_to = line.reply_to.map(|earlier| side.renamed.get(&earlier).copied().unwrap_or(earlier));
                messages.push(PlanMessage { id: next_id, reply_to, ..line });
                placed.insert(key, next_id);
                next_id += 1;
                next_id - 1
            }
        };
        side.renamed.insert(old_id, id);
        if old_id <= side.agent_read {
            read.insert(id);
        }
    }
    let unread = messages.iter().find(|m| m.author == Author::User && !read.contains(&m.id)).map(|m| m.id);
    let first_unread = unread.unwrap_or(next_id);
    // The oldest lines make room, as when one is posted; an unread one stays, and the merge is refused.
    while messages.len() > MAX_MESSAGES && messages.first().is_some_and(|oldest| oldest.id < first_unread) {
        messages.remove(0);
    }
    // One mark cannot say "read" after "unread", so a line the agent has read may reach it again.
    (messages, first_unread - 1)
}

/// One side's lines still to be placed, oldest first.
struct Side {
    lines: Peekable<IntoIter<PlanMessage>>,
    agent_read: u64,
    /// The id each placed line has now, by the id it had on this side.
    renamed: BTreeMap<u64, u64>,
}

/// What tells a line from every other whatever its id: when it was written, its text, its step and
/// whether the person wrote it. Sorts by time first.
type LineKey = (u64, String, Option<PlanNodeId>, bool);

fn line_key(line: &PlanMessage) -> LineKey {
    (line.at, line.text.clone(), line.node.clone(), line.author == Author::User)
}

#[cfg(test)]
mod tests {
    use cel_core::{DecisionOption, NewMessage, PlanOp, PlanRef, ReleaseOp, Topic};

    use super::*;

    fn nid(raw: &str) -> PlanNodeId {
        PlanNodeId::new(raw).expect("id")
    }

    fn add(id: &str) -> Vec<PlanOp> {
        vec![
            PlanOp::AddNode { id: nid(id), title: id.to_owned(), notes: String::new() },
            edge("start", id),
            edge(id, "complete"),
        ]
    }

    fn edge(from: &str, to: &str) -> PlanOp {
        PlanOp::AddEdge { from: nid(from), to: nid(to) }
    }

    fn status(id: &str, status: PlanStatus) -> PlanOp {
        PlanOp::SetStatus { id: nid(id), status }
    }

    fn title(id: &str, title: &str) -> PlanOp {
        PlanOp::UpdateNode { id: nid(id), title: Some(title.to_owned()), notes: None }
    }

    fn with(plan: &Plan, ops: &[PlanOp]) -> Plan {
        plan.apply(ops).expect("ops apply")
    }

    fn say(plan: &Plan, author: Author, text: &str, at: u64) -> Plan {
        plan.post(&NewMessage::new(author, Topic::General, text), at).expect("post")
    }

    /// Steps `a` and `b`, side by side, and a decision `d` between `x` and `y`.
    fn base() -> Plan {
        let option = |id: &str| DecisionOption { id: nid(id), label: id.to_owned(), description: String::new() };
        let mut ops = [add("a"), add("b")].concat();
        ops.push(PlanOp::AddDecision {
            id: nid("d"),
            question: "Which?".to_owned(),
            notes: String::new(),
            options: vec![option("x"), option("y")],
        });
        ops.push(edge("start", "d"));
        ops.push(PlanOp::AddBranch { decision: nid("d"), option: nid("x"), to: nid("complete") });
        with(&Plan::new("work", "Work").expect("plan"), &ops)
    }

    #[test]
    fn test_merge_plans_combines_changes_to_different_parts() {
        let base = base();
        let reference = |path: &str| PlanRef { codebase: None, path: path.to_owned(), symbol: None, note: None };
        let refer = |path: &str| PlanOp::AddRef { id: nid("b"), reference: reference(path) };
        let ours = with(&base, &[add("c"), vec![status("a", PlanStatus::InProgress), refer("one.rs")]].concat());
        let theirs = with(
            &base,
            &[
                add("e"),
                vec![title("a", "Renamed"), refer("two.rs"), PlanOp::SetDescription { description: "why".to_owned() }],
            ]
            .concat(),
        );
        let merged = merge_plans(&base, &ours, &theirs).expect("merge");
        let a = merged.node(&nid("a")).expect("a");
        assert_eq!((a.title.as_str(), a.status), ("Renamed", PlanStatus::InProgress));
        assert_eq!(merged.node(&nid("b")).expect("b").refs, [reference("two.rs"), reference("one.rs")]);
        assert!(merged.node(&nid("c")).is_some() && merged.node(&nid("e")).is_some());
        assert_eq!((merged.description.as_str(), merged.edges.len()), ("why", base.edges.len() + 4));
    }

    #[test]
    fn test_merge_plans_a_removal_holds_when_the_other_side_left_the_step_alone() {
        let base = base();
        let ours = with(&base, &[PlanOp::RemoveNode { id: nid("b") }]);
        let theirs = with(&base, &[title("a", "Renamed")]);
        for merged in [merge_plans(&base, &ours, &theirs), merge_plans(&base, &theirs, &ours)] {
            let merged = merged.expect("merge");
            assert!(merged.node(&nid("b")).is_none());
            assert_eq!(merged.edges, ours.edges);
        }
    }

    #[test]
    fn test_merge_plans_a_step_one_started_and_the_other_finished_is_finished() {
        let base = base();
        let ours = with(&base, &[status("a", PlanStatus::InProgress)]);
        let theirs = with(&ours, &[status("a", PlanStatus::Done)]);
        for merged in [merge_plans(&base, &ours, &theirs), merge_plans(&base, &theirs, &ours)] {
            assert_eq!(merged.expect("merge").node(&nid("a")).expect("a").status, PlanStatus::Done);
        }
    }

    #[test]
    fn test_merge_plans_names_every_clash_whichever_side_is_ours() {
        let base = base();
        let decide = |option: &str| PlanOp::Decide { id: nid("d"), option: nid(option) };
        let block = PlanOp::Block { id: nid("a"), question: "How?".to_owned() };
        let after = [edge("b", "a"), PlanOp::RemoveEdge { from: nid("start"), to: nid("a") }];
        for (what, ours, theirs, says) in [
            ("titles", vec![title("a", "One")], vec![title("a", "Two")], "the title of step a"),
            ("options taken", vec![decide("x")], vec![decide("y")], "the status of step d"),
            ("status", vec![block], vec![status("a", PlanStatus::InProgress)], "the status of step a"),
            ("a removal", vec![PlanOp::RemoveNode { id: nid("a") }], vec![title("a", "Two")], "step a, which one"),
            ("two steps, one id", add("c"), [add("c"), vec![title("c", "Other")]].concat(), "step c, which each"),
            ("broken rules", vec![status("a", PlanStatus::InProgress)], after.to_vec(), "do not fit together"),
        ] {
            let (ours, theirs) = (with(&base, &ours), with(&base, &theirs));
            for clash in [merge_plans(&base, &ours, &theirs), merge_plans(&base, &theirs, &ours)] {
                let clash = clash.expect_err(what);
                assert!(clash.contains(says), "{what}: {clash}");
            }
        }
    }

    #[test]
    fn test_merge_plans_puts_both_chats_in_order_under_ids_neither_side_used() {
        let base = say(&base(), Author::User, "hello", 1);
        let ours = say(&base, Author::Agent, "ours", 10);
        let ours = ours.post(&NewMessage::new(Author::User, Topic::Message(2), "reply"), 30).expect("reply");
        let theirs = say(&base, Author::User, "theirs", 20);
        for merged in [merge_plans(&base, &ours, &theirs), merge_plans(&base, &theirs, &ours)] {
            let merged = merged.expect("merge");
            let lines: Vec<_> = merged.messages.iter().map(|m| (m.id, m.text.as_str(), m.reply_to)).collect();
            assert_eq!(lines, [(1, "hello", None), (4, "ours", None), (5, "theirs", None), (6, "reply", Some(4))]);
            merged.validate().expect("valid");
        }
    }

    #[test]
    fn test_merge_plans_never_hides_an_unread_line_from_the_agent() {
        let base = say(&base(), Author::User, "old", 1);
        // The agent here read its line 2; the teammate's line 2 was never shown to it.
        let ours = say(&base, Author::User, "seen", 20).read_by_agent(2);
        let theirs = say(&base, Author::User, "unseen", 10);
        let merged = merge_plans(&base, &ours, &theirs).expect("merge");
        let unread = |plan: &Plan| plan.unread_for_agent().iter().map(|m| m.text.clone()).collect::<Vec<_>>();
        assert_eq!(unread(&merged), ["unseen", "seen"], "a read line may come again, an unread one is never lost");
        assert!(unread(&merged.read_by_agent(2)).contains(&"unseen".to_owned()), "a late mark for the old id");

        let all_read = merge_plans(&base, &ours, &theirs.read_by_agent(2)).expect("merge");
        assert!(unread(&all_read).is_empty());

        // Only one side wrote: its ids stay, and the other side's mark covers only what it had.
        let marked = base.read_by_agent(1);
        let merged = merge_plans(&base, &marked, &theirs).expect("merge");
        assert_eq!((unread(&merged), merged.messages), (vec!["unseen".to_owned()], theirs.messages));
    }

    /// A merge that lost the race to be sent is merged again with what won it.
    #[test]
    fn test_merge_plans_merging_a_merged_plan_again_neither_doubles_nor_hides_a_line() {
        let base = say(&base(), Author::User, "old", 1).read_by_agent(1);
        let ours = say(&base, Author::User, "ours", 20).read_by_agent(2);
        let theirs = say(&say(&base, Author::Agent, "theirs", 10), Author::User, "unseen", 30);
        let once = merge_plans(&base, &ours, &theirs).expect("merge").read_by_agent(4);
        let later = say(&theirs, Author::Agent, "later", 40);
        let twice = merge_plans(&theirs, &once, &later).expect("merge again");
        let mut texts: Vec<_> = twice.messages.iter().map(|m| m.text.as_str()).collect();
        texts.sort_unstable();
        assert_eq!(texts, ["later", "old", "ours", "theirs", "unseen"]);
        assert!(twice.unread_for_agent().iter().any(|m| m.text == "unseen"));
        twice.validate().expect("valid");
        let settled = merge_plans(&later, &twice, &later).expect("merge");
        assert_eq!(settled.messages, twice.messages, "nothing new there, nothing changes here");
    }

    #[test]
    fn test_merge_plans_a_full_chat_drops_read_lines_and_refuses_to_drop_unread_ones() {
        let fill = |plan: &Plan, author: Author, count: usize, at: u64| {
            (0..count).fold(plan.clone(), |plan, n| say(&plan, author, &format!("{n}"), at))
        };
        let base = base();
        let half = MAX_MESSAGES / 2 + 1;
        let merge = |author| merge_plans(&base, &fill(&base, author, half, 1), &fill(&base, author, half, 2));
        assert_eq!(merge(Author::Agent).expect("merge").messages.len(), MAX_MESSAGES);
        assert!(merge(Author::User).expect_err("full").contains("messages"));
    }

    #[test]
    fn test_merge_plans_lines_both_sides_already_have_are_not_doubled() {
        let base = base();
        let sent = say(&base, Author::Agent, "sent", 1);
        let ours = say(&sent, Author::Agent, "more", 2);
        let theirs = with(&sent, &[title("a", "Renamed")]);
        let merged = merge_plans(&base, &ours, &theirs).expect("merge");
        assert_eq!(merged.messages, ours.messages);
    }

    #[test]
    fn test_merge_releases_combines_needs_and_refuses_a_change_beside_a_sign_off() {
        let need = |plan: &str| ReleaseOp::AddNeed { plan: plan.to_owned(), needs: "first".to_owned() };
        let base = Release::new("v2", "Two").expect("release");
        let ours = base.apply(&[need("a")]).expect("apply");
        let theirs = base.apply(&[need("b"), ReleaseOp::SetTitle { title: "Second".to_owned() }]).expect("apply");
        let merged = merge_releases(&base, &ours, &theirs).expect("merge");
        assert_eq!((merged.title.as_str(), merged.needs.len()), ("Second", 2));

        let shipped = base.ship(9).expect("ship");
        assert!(merge_releases(&base, &shipped, &theirs).expect_err("shipped").contains("shipped"));
        let renamed = base.apply(&[ReleaseOp::SetTitle { title: "Other".to_owned() }]).expect("apply");
        assert!(merge_releases(&base, &renamed, &theirs).expect_err("titles").contains("the title"));
    }

    #[test]
    fn test_complete_follows_the_merged_steps() {
        let finish = |id: &str| [status(id, PlanStatus::InProgress), status(id, PlanStatus::Done)];
        let base = with(&Plan::new("p", "P").expect("plan"), &[add("a"), add("b")].concat());
        let both = merge_plans(&base, &with(&base, &finish("a")), &with(&base, &finish("b"))).expect("merge");
        assert!(both.is_complete(), "each side finished one of the last two steps");

        let added = with(&base, &add("c"));
        let open = merge_plans(&base, &with(&with(&base, &finish("a")), &finish("b")), &added).expect("merge");
        assert!(!open.is_complete(), "one side finished the plan, the other added a step");
    }
}
