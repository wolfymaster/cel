use std::cmp::Ordering;

use canvas_core::{Id, Ref, RuleName, RuleSeverity};
use serde::{Serialize, Serializer};

/// One element a rule flags. `invariant_id` names the invariant node that references the rule, and
/// is `None` for a rule no invariant references. Refs serialize as `node:<id>` and `edge:<id>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Violation {
    pub invariant_id: Option<Id>,
    pub rule: RuleName,
    pub severity: RuleSeverity,
    #[serde(serialize_with = "refs_as_text")]
    pub element_refs: Vec<Ref>,
    pub message: String,
}

fn refs_as_text<S: Serializer>(refs: &[Ref], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(refs.iter().map(ToString::to_string))
}

impl Violation {
    /// The identity of a violation across models, which is what a merge compares: the rule and the
    /// flagged elements. Which invariant reports it, and how it is worded, do not matter, so
    /// linking an invariant to an already-violated rule makes nothing new. A violation that flags
    /// no element has only its message to tell it apart, so the message joins the identity then.
    pub(crate) fn key(&self) -> (&RuleName, &[Ref], &str) {
        let message = if self.element_refs.is_empty() { self.message.as_str() } else { "" };
        (&self.rule, &self.element_refs, message)
    }

    /// Orders by rule, then invariant (none first), then flagged elements, then severity and
    /// message, so output is stable.
    pub(crate) fn order(&self, other: &Self) -> Ordering {
        (&self.rule, &self.invariant_id, &self.element_refs, self.severity, &self.message).cmp(&(
            &other.rule,
            &other.invariant_id,
            &other.element_refs,
            other.severity,
            &other.message,
        ))
    }
}
