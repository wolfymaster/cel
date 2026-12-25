//! The chat of a plan: messages between the person watching it and the agent working it.
//!
//! A message knows the one it answers, so several conversations can run in one chat without being
//! mistaken for each other. A question that blocks a step is a message too, and answering it is
//! what unblocks the step.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{MAX_TEXT_CHARS, Plan, PlanError, PlanNode, PlanNodeId, PlanNodeKind, PlanStatus, check_text};

/// A chat keeps this many of its newest messages, so a plan file stays small.
pub const MAX_MESSAGES: usize = 200;
pub const MAX_MESSAGE_CHARS: usize = 2000;

/// Who wrote a [`PlanMessage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Author {
    User,
    Agent,
}

/// One line of a plan's chat between the person watching it and the agent working it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanMessage {
    /// 1, 2, 3, ... in posting order: the key the agent's read mark counts against.
    pub id: u64,
    pub author: Author,
    /// The node the message is about, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<PlanNodeId>,
    /// The earlier message this one answers. That message may have left the chat since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<u64>,
    pub text: String,
    /// The text is the question that blocked `node`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub asks: bool,
    /// The question that was open on `node` when the person replied. Answering clears it from the
    /// node, so the reply keeps it for an agent that reads the answer later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// The option the person picked, when the message is a decision taken from the page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picked: Option<PlanNodeId>,
    /// Unix milliseconds, taken from the app's clock when the message was posted.
    pub at: u64,
}

fn is_false(value: &bool) -> bool {
    !value
}

/// What a new message is about.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Topic {
    /// The writer did not say. From the person, it answers the one blocked step when there is
    /// exactly one.
    #[default]
    Unstated,
    /// Nothing in particular, on purpose.
    General,
    Step(PlanNodeId),
    /// Answers the message with this id, and so is about the same step.
    Message(u64),
}

/// A message to be posted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewMessage {
    pub author: Author,
    pub topic: Topic,
    pub text: String,
}

impl NewMessage {
    pub fn new(author: Author, topic: Topic, text: impl Into<String>) -> Self {
        Self { author, topic, text: text.into() }
    }
}

impl Plan {
    /// The plan with one more chat line, at `at` (unix milliseconds). The oldest line makes room
    /// when the chat is full. Fails when the text is empty, too long or has a control character,
    /// when the topic names a node or message the plan does not have, or when the chat is full of
    /// lines the agent has not read.
    ///
    /// A line from the person about a blocked node answers its question: the node goes back to
    /// `proposed`. A blocked decision stays blocked, because only an option takes it, and so does a
    /// node when the line answers an older question than the one open on it.
    pub fn post(&self, new: &NewMessage, at: u64) -> Result<Plan, PlanError> {
        check_message(&new.text, MAX_MESSAGE_CHARS)?;
        let (mut node, mut reply_to) = match &new.topic {
            Topic::Unstated | Topic::General => (None, None),
            Topic::Step(node) => (Some(node.clone()), None),
            Topic::Message(id) => {
                let target = self.message(*id).ok_or(PlanError::UnknownMessage(*id))?;
                (target.node.clone(), Some(*id))
            }
        };
        let from_person = new.author == Author::User;
        let blocked = self.blocked();
        if from_person
            && new.topic == Topic::Unstated
            && let [only] = blocked.as_slice()
        {
            node = Some(only.id.clone());
        }
        let asked = blocked.into_iter().find(|open| from_person && Some(&open.id) == node.as_ref());
        let open_question = asked.and_then(|open| self.open_question(open));
        let stale =
            |id: u64| self.message(id).is_some_and(|m| m.asks) && open_question.is_none_or(|open| open.id != id);
        let asked = asked.filter(|_| !reply_to.is_some_and(stale));
        if asked.is_some() {
            reply_to = reply_to.or(open_question.map(|open| open.id));
        }

        let mut next = self.push(PlanMessage {
            id: 0,
            author: new.author,
            node,
            reply_to,
            text: new.text.clone(),
            asks: false,
            question: asked.and_then(|open| open.blocker.clone()),
            picked: None,
            at,
        })?;
        if let Some(open) = asked
            && open.kind != PlanNodeKind::Decision
        {
            next.set_status(&open.id, PlanStatus::Proposed)?;
        }
        Ok(next.settled())
    }

    /// The plan with the question that blocks `node` put to the person. Fails with `UnknownNode`,
    /// and like `post`; a node that is not blocked has no question, and the plan is unchanged.
    pub fn post_question(&self, node: &PlanNodeId, at: u64) -> Result<Plan, PlanError> {
        let blocked = self.node(node).ok_or_else(|| PlanError::UnknownNode(node.clone()))?;
        let Some(question) = &blocked.blocker else {
            return Ok(self.clone());
        };
        self.push(PlanMessage {
            id: 0,
            author: Author::Agent,
            node: Some(node.clone()),
            reply_to: None,
            text: question.clone(),
            asks: true,
            question: None,
            picked: None,
            at,
        })
    }

    /// The plan with a line saying the person picked `option` on the decision `node`, whose
    /// question `asked` answers when there was one. Fails like `post`.
    pub fn post_pick(
        &self,
        node: &PlanNodeId,
        option: &PlanNodeId,
        asked: Option<&PlanMessage>,
        at: u64,
    ) -> Result<Plan, PlanError> {
        let decision = self.node(node).ok_or_else(|| PlanError::UnknownNode(node.clone()))?;
        let unknown = || PlanError::UnknownOption { node: node.clone(), option: option.clone() };
        let taken = decision.options.iter().find(|o| &o.id == option).ok_or_else(unknown)?;
        self.push(PlanMessage {
            id: 0,
            author: Author::User,
            node: Some(node.clone()),
            reply_to: asked.map(|question| question.id),
            text: format!("I chose \"{}\" for: {}", taken.label, decision.title),
            asks: false,
            question: asked.map(|question| question.text.clone()),
            picked: Some(option.clone()),
            at,
        })
    }

    /// Adds `message` under the next free id.
    fn push(&self, message: PlanMessage) -> Result<Plan, PlanError> {
        if let Some(node) = &message.node
            && self.node(node).is_none()
        {
            return Err(PlanError::MessageNode(node.clone()));
        }
        let mut next = self.clone();
        if next.messages.len() >= MAX_MESSAGES {
            if next.messages.first().is_some_and(|oldest| self.is_unread(oldest)) {
                return Err(PlanError::TooMany { what: "messages", limit: MAX_MESSAGES });
            }
            next.messages.remove(0);
        }
        let id = self.messages.last().map_or(1, |last| last.id + 1);
        next.messages.push(PlanMessage { id, ..message });
        Ok(next)
    }

    /// The message `id`, unless it never existed or has left the chat.
    pub fn message(&self, id: u64) -> Option<&PlanMessage> {
        self.messages.binary_search_by_key(&id, |m| m.id).ok().and_then(|at| self.messages.get(at))
    }

    /// The message that asked what `node` is blocked on.
    pub fn open_question(&self, node: &PlanNode) -> Option<&PlanMessage> {
        let blocker = node.blocker.as_ref()?;
        let latest = self.messages.iter().rev().find(|m| m.asks && m.node.as_ref() == Some(&node.id))?;
        (&latest.text == blocker).then_some(latest)
    }

    /// The id of the message that began the conversation `message` belongs to.
    pub fn thread_root(&self, message: &PlanMessage) -> u64 {
        let mut root = message;
        while let Some(earlier) = root.reply_to {
            match self.message(earlier) {
                Some(found) => root = found,
                None => return earlier,
            }
        }
        root.id
    }

    /// The rest of the conversation `message` belongs to, up to it, oldest first.
    pub fn thread_before(&self, message: &PlanMessage) -> Vec<&PlanMessage> {
        let root = self.thread_root(message);
        self.messages.iter().filter(|m| m.id < message.id && self.thread_root(m) == root).collect()
    }

    fn is_unread(&self, message: &PlanMessage) -> bool {
        message.author == Author::User && message.id > self.agent_read
    }

    /// The user's messages the agent has not read yet, oldest first.
    pub fn unread_for_agent(&self) -> Vec<&PlanMessage> {
        self.messages.iter().filter(|m| self.is_unread(m)).collect()
    }

    /// The plan with every message up to id `up_to` counted as read by the agent. The mark never
    /// moves back, nor past the newest message, so a message still to come cannot be marked.
    pub fn read_by_agent(&self, up_to: u64) -> Plan {
        let newest = self.messages.last().map_or(0, |last| last.id);
        let mut next = self.clone();
        next.agent_read = self.agent_read.max(up_to.min(newest));
        next
    }

    pub(super) fn validate_messages(&self) -> Result<(), PlanError> {
        if self.messages.len() > MAX_MESSAGES {
            return Err(PlanError::TooMany { what: "messages", limit: MAX_MESSAGES });
        }
        let mut previous = 0;
        for message in &self.messages {
            if message.id <= previous {
                return Err(PlanError::InvalidMessage("ids must count up"));
            }
            // What makes walking a thread end.
            if message.reply_to.is_some_and(|earlier| earlier >= message.id) {
                return Err(PlanError::InvalidMessage("a reply must come after what it answers"));
            }
            previous = message.id;
            check_message(&message.text, if message.asks { MAX_TEXT_CHARS } else { MAX_MESSAGE_CHARS })?;
        }
        Ok(())
    }
}

fn check_message(text: &str, limit: usize) -> Result<(), PlanError> {
    if text.trim().is_empty() {
        return Err(PlanError::InvalidMessage("must not be empty"));
    }
    check_text("message", text, limit, true)
}

#[cfg(test)]
mod tests {
    use super::super::{DecisionOption, PlanOp};
    use super::*;

    fn nid(raw: &str) -> PlanNodeId {
        PlanNodeId::new(raw).expect("id")
    }

    fn edge(from: &str, to: &str) -> PlanOp {
        PlanOp::AddEdge { from: nid(from), to: nid(to) }
    }

    /// `start` to `complete` through the tasks a, b and the decision d, side by side.
    fn plan() -> Plan {
        let task = |id: &str| PlanOp::AddNode { id: nid(id), title: id.to_owned(), notes: String::new() };
        let option = |id: &str| DecisionOption { id: nid(id), label: id.to_uppercase(), description: String::new() };
        let branch = |id: &str| PlanOp::AddBranch { decision: nid("d"), option: nid(id), to: nid("complete") };
        let decision = PlanOp::AddDecision {
            id: nid("d"),
            question: "Which store?".to_owned(),
            notes: String::new(),
            options: vec![option("pg"), option("lite")],
        };
        Plan::new("p", "P")
            .and_then(|p| {
                p.apply(&[
                    task("a"),
                    task("b"),
                    decision,
                    edge("start", "a"),
                    edge("a", "complete"),
                    edge("start", "b"),
                    edge("b", "complete"),
                    edge("start", "d"),
                    branch("pg"),
                    PlanOp::AddBranch { decision: nid("d"), option: nid("lite"), to: nid("a") },
                ])
            })
            .expect("plan")
    }

    fn ask(plan: &Plan, node: &str, question: &str) -> Plan {
        plan.apply(&[PlanOp::Block { id: nid(node), question: question.to_owned() }])
            .and_then(|p| p.post_question(&nid(node), 1))
            .expect("ask")
    }

    fn say(plan: &Plan, author: Author, topic: Topic, text: &str) -> Plan {
        plan.post(&NewMessage::new(author, topic, text), 2).expect("post")
    }

    fn status_of(plan: &Plan, id: &str) -> PlanStatus {
        plan.node(&nid(id)).expect("node").status
    }

    fn last(plan: &Plan) -> &PlanMessage {
        plan.messages.last().expect("a message")
    }

    #[test]
    fn test_a_reply_answers_the_open_question_it_is_about() {
        let one = ask(&plan(), "a", "which?");
        for topic in [Topic::Step(nid("a")), Topic::Message(1), Topic::Unstated] {
            let answered = say(&one, Author::User, topic, "postgres");
            assert_eq!(status_of(&answered, "a"), PlanStatus::Proposed);
            let line = last(&answered);
            assert_eq!((line.node.clone(), line.reply_to), (Some(nid("a")), Some(1)), "linked to the question");
            assert_eq!(line.question.as_deref(), Some("which?"));
            answered.validate().expect("valid");
        }
        let decision = say(&ask(&plan(), "d", "which store?"), Author::User, Topic::Unstated, "the first, I think");
        assert_eq!(status_of(&decision, "d"), PlanStatus::Blocked, "only an option takes a decision");
        assert_eq!(last(&decision).question.as_deref(), Some("which store?"));
    }

    #[test]
    fn test_a_message_about_something_else_leaves_the_question_open() {
        let one = ask(&say(&plan(), Author::Agent, Topic::Step(nid("b")), "b is under way"), "a", "which?");
        for topic in [Topic::General, Topic::Step(nid("b")), Topic::Message(1)] {
            let said = say(&one, Author::User, topic.clone(), "looks good");
            assert_eq!(status_of(&said, "a"), PlanStatus::Blocked, "{topic:?}");
            assert_eq!(last(&said).question, None);
        }
        let two = say(&ask(&one, "b", "how?"), Author::User, Topic::Unstated, "yes");
        assert_eq!((two.blocked().len(), last(&two).node.clone()), (2, None), "which one is not guessed");
        let own = say(&one, Author::Agent, Topic::Step(nid("a")), "for context");
        assert_eq!(status_of(&own, "a"), PlanStatus::Blocked, "the agent does not answer itself");
    }

    #[test]
    fn test_a_late_answer_to_an_older_question_does_not_answer_the_new_one() {
        let first = say(&ask(&plan(), "a", "which?"), Author::User, Topic::Message(1), "postgres");
        let second = ask(&first, "a", "which version?");
        let late = say(&second, Author::User, Topic::Message(1), "or sqlite");
        assert_eq!(status_of(&late, "a"), PlanStatus::Blocked);
        assert_eq!((last(&late).reply_to, last(&late).question.clone()), (Some(1), None));
        let right = say(&late, Author::User, Topic::Message(3), "17");
        assert_eq!(
            (status_of(&right, "a"), last(&right).question.as_deref()),
            (PlanStatus::Proposed, Some("which version?"))
        );
    }

    #[test]
    fn test_threads_keep_conversations_apart() {
        let mut chat = say(&plan(), Author::Agent, Topic::Step(nid("a")), "a?");
        chat = say(&chat, Author::Agent, Topic::Step(nid("b")), "b?");
        chat = say(&chat, Author::User, Topic::Message(1), "about a");
        chat = say(&chat, Author::User, Topic::Message(2), "about b");
        chat = say(&chat, Author::Agent, Topic::Message(3), "more on a");
        chat = say(&chat, Author::User, Topic::Message(5), "fine");
        assert_eq!(chat.thread_before(last(&chat)).iter().map(|m| m.id).collect::<Vec<_>>(), [1, 3, 5]);
        assert_eq!(last(&chat).node, Some(nid("a")), "a reply stays on the step of its thread");
        let missing = chat.post(&NewMessage::new(Author::User, Topic::Message(99), "hi"), 1);
        assert!(matches!(missing, Err(PlanError::UnknownMessage(99))));
    }

    #[test]
    fn test_a_pick_answers_the_question_and_names_the_option() {
        let asked = ask(&plan(), "d", "which store?");
        let picked = asked.post_pick(&nid("d"), &nid("pg"), asked.message(1), 3).expect("pick");
        let line = last(&picked);
        assert_eq!((line.reply_to, line.picked.clone()), (Some(1), Some(nid("pg"))));
        assert_eq!(line.text, "I chose \"PG\" for: Which store?");
        assert!(matches!(asked.post_pick(&nid("d"), &nid("nope"), None, 3), Err(PlanError::UnknownOption { .. })));
    }

    #[test]
    fn test_chat_posts_number_up_and_the_agent_reads_only_the_users_unread() {
        let said = say(&plan(), Author::User, Topic::Step(nid("a")), "use postgres");
        let said = say(&said, Author::Agent, Topic::General, "ok");
        let said = say(&said, Author::User, Topic::General, "and add an index");
        assert_eq!(said.messages.iter().map(|m| m.id).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(said.unread_for_agent().iter().map(|m| m.id).collect::<Vec<_>>(), [1, 3]);
        assert_eq!(said.read_by_agent(1).unread_for_agent().len(), 1, "only what the agent names is read");
        assert_eq!(said.read_by_agent(99).agent_read, 3, "a message still to come stays unread");
        let read = said.read_by_agent(3);
        assert_eq!(read.read_by_agent(1).agent_read, 3, "the mark never moves back");
        assert!(read.unread_for_agent().is_empty());
        assert_eq!(say(&read, Author::User, Topic::General, "one more").unread_for_agent().len(), 1);
    }

    #[test]
    fn test_chat_refuses_bad_messages() {
        let plan = plan();
        let post = |topic: Topic, text: &str| plan.post(&NewMessage::new(Author::User, topic, text), 1);
        assert!(matches!(post(Topic::General, " "), Err(PlanError::InvalidMessage(_))));
        assert!(matches!(post(Topic::General, "bell\u{7}"), Err(PlanError::InvalidText { .. })));
        assert!(matches!(post(Topic::General, &"x".repeat(MAX_MESSAGE_CHARS + 1)), Err(PlanError::TextTooLong { .. })));
        assert!(matches!(post(Topic::Step(nid("nope")), "hi"), Err(PlanError::MessageNode(_))));
        let mut looped = say(&plan, Author::User, Topic::General, "hi");
        looped.messages[0].reply_to = Some(1);
        assert!(matches!(looped.validate(), Err(PlanError::InvalidMessage(_))));
    }

    #[test]
    fn test_a_full_chat_drops_its_oldest_line_but_never_an_unread_one() {
        let mut full = plan();
        for _ in 0..MAX_MESSAGES {
            full = say(&full, Author::User, Topic::General, "hi");
        }
        let refused = full.post(&NewMessage::new(Author::User, Topic::General, "hi"), 1);
        assert!(matches!(refused, Err(PlanError::TooMany { .. })));
        let answered = say(&full.read_by_agent(1), Author::Agent, Topic::Message(1), "got it");
        assert_eq!((answered.messages.len(), answered.messages[0].id), (MAX_MESSAGES, 2));
        assert_eq!(answered.thread_root(last(&answered)), 1, "a thread outlives the message that began it");
        answered.validate().expect("valid");
    }
}
