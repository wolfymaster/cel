//! What the references in chat text lead to.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::PoisonError;

use cel_core::{ChangeKind, Clock, Element, Entropy, Id, Mention, Node, Piece, PlanNodeId, PlanStatus, Ref, pieces};
use serde::{Deserialize, Serialize};

use super::App;
use crate::error::Error;
use crate::plan_tree::PlanMap;

/// Something chat text can refer to, as it is now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Target {
    Step {
        plan: String,
        step: PlanNodeId,
        title: String,
        status: PlanStatus,
    },
    Plan {
        plan: String,
        title: String,
    },
    Release {
        release: String,
        title: String,
    },
    /// An element of the diagram; `layer` names the layer that adds it, when it is not merged yet.
    Node {
        node: Id,
        name: String,
        kind: String,
        contract: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layer: Option<String>,
    },
}

/// A diagram element and where it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Located {
    pub node: Node,
    /// The layer to see the element on; `None` when the base has it.
    pub layer: Option<String>,
}

/// The references of some texts of one plan's chat, resolved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Resolved {
    mentions: BTreeMap<Mention, Target>,
    codes: BTreeMap<String, Target>,
}

impl Resolved {
    /// What `piece` leads to: a reference, or code that is exactly the id of a step of this plan or
    /// of a diagram element. `None` for anything else and for what no longer exists.
    pub fn target(&self, piece: &Piece<'_>) -> Option<&Target> {
        match piece {
            Piece::Mention(mention) => self.mentions.get(mention),
            Piece::Code(code) => self.codes.get(*code),
            Piece::Text(_) | Piece::Url(_) => None,
        }
    }

    /// Everything the texts lead to, each once.
    pub fn into_targets(self) -> Vec<Target> {
        let mut out: Vec<Target> = Vec::new();
        for target in self.mentions.into_values().chain(self.codes.into_values()) {
            if !out.contains(&target) {
                out.push(target);
            }
        }
        out
    }
}

fn step(plans: &PlanMap, plan: &str, id: &PlanNodeId) -> Option<Target> {
    let node = plans.get(plan)?.node(id)?;
    Some(Target::Step { plan: plan.to_owned(), step: id.clone(), title: node.title.clone(), status: node.status })
}

/// What the live layers add, read from the store once and only when a lookup gets that far.
#[derive(Default)]
struct AddedNodes(Option<BTreeMap<Id, Located>>);

impl<C: Clock + Clone, E: Entropy> App<C, E> {
    fn live_layers(&self) -> Result<Vec<String>, Error> {
        Ok(self.layers()?.into_iter().filter(|layer| !layer.terminal).map(|layer| layer.name).collect())
    }

    /// Finds the diagram element `id`: in the live layer `preferred` when it adds or changes the
    /// element, else in the base, else in the first live layer that adds it.
    pub fn locate_node(&self, id: &Id, preferred: Option<&str>) -> Result<Option<Located>, Error> {
        if let Some(layer) = preferred
            && self.live_layers()?.iter().any(|live| live == layer)
            && let Some(change) = self.record(layer)?.changes.remove(&Ref::Node(id.clone()))
            && let Some(Element::Node(node)) = change.after
        {
            return Ok(Some(Located { node, layer: Some(layer.to_owned()) }));
        }
        self.locate(id, &mut AddedNodes::default())
    }

    fn locate(&self, id: &Id, added: &mut AddedNodes) -> Result<Option<Located>, Error> {
        let held = self.base.read().unwrap_or_else(PoisonError::into_inner).model.nodes.get(id).cloned();
        if let Some(node) = held {
            return Ok(Some(Located { node, layer: None }));
        }
        let nodes = match &mut added.0 {
            Some(nodes) => nodes,
            unread => unread.insert(self.added_nodes()?),
        };
        Ok(nodes.get(id).cloned())
    }

    fn added_nodes(&self) -> Result<BTreeMap<Id, Located>, Error> {
        let mut nodes = BTreeMap::new();
        for layer in self.live_layers()? {
            for change in self.record(&layer)?.changes.into_values().filter(|c| c.kind == ChangeKind::Added) {
                if let Some(Element::Node(node)) = change.after {
                    nodes.entry(node.id.clone()).or_insert_with(|| Located { node, layer: Some(layer.clone()) });
                }
            }
        }
        Ok(nodes)
    }

    fn node_target(&self, id: &Id, added: &mut AddedNodes) -> Result<Option<Target>, Error> {
        Ok(self.locate(id, added)?.map(|found| Target::Node {
            node: found.node.id,
            name: found.node.name,
            kind: found.node.kind.as_str().to_owned(),
            contract: found.node.contract,
            layer: found.layer,
        }))
    }

    fn resolve_mention(
        &self,
        plans: &PlanMap,
        plan: &str,
        mention: &Mention,
        added: &mut AddedNodes,
    ) -> Result<Option<Target>, Error> {
        Ok(match mention {
            Mention::Step { plan: other, node } => step(plans, other.as_deref().unwrap_or(plan), node),
            Mention::Plan(name) => {
                plans.get(name).map(|found| Target::Plan { plan: name.clone(), title: found.title.clone() })
            }
            Mention::Release(name) => match self.get_release(name) {
                Ok(view) => Some(Target::Release { release: name.clone(), title: view.release.title }),
                Err(Error::UnknownRelease(_)) => None,
                Err(error) => return Err(error),
            },
            Mention::Node(id) => self.node_target(id, added)?,
        })
    }

    /// Resolves the references in `texts`, which belong to the chat of `plan`.
    pub(crate) fn resolve<'t>(
        &self,
        plans: &PlanMap,
        plan: &str,
        texts: impl IntoIterator<Item = &'t str>,
    ) -> Result<Resolved, Error> {
        let mut mentions = BTreeSet::new();
        let mut codes = BTreeSet::new();
        for piece in texts.into_iter().flat_map(pieces) {
            match piece {
                Piece::Mention(mention) => {
                    mentions.insert(mention);
                }
                Piece::Code(code) => {
                    codes.insert(code);
                }
                Piece::Text(_) | Piece::Url(_) => {}
            }
        }
        let mut added = AddedNodes::default();
        let mut out = Resolved::default();
        for mention in mentions {
            if let Some(target) = self.resolve_mention(plans, plan, &mention, &mut added)? {
                out.mentions.insert(mention, target);
            }
        }
        for code in codes {
            let target = match PlanNodeId::new(code).ok().and_then(|id| step(plans, plan, &id)) {
                Some(found) => Some(found),
                None => match Id::new(code) {
                    Ok(id) => self.node_target(&id, &mut added)?,
                    Err(_) => None,
                },
            };
            if let Some(target) = target {
                out.codes.insert(code.to_owned(), target);
            }
        }
        Ok(out)
    }

    /// Resolves the references in the whole chat of `plan`. Fails with `UnknownPlan`.
    pub fn chat_references(&self, plan: &str) -> Result<Resolved, Error> {
        let plans = self.plan_snapshot()?;
        let chat = plans.get(plan).ok_or_else(|| Error::UnknownPlan(plan.to_owned()))?;
        let questions = chat.nodes.iter().filter_map(|node| node.blocker.as_deref());
        self.resolve(&plans, plan, chat.messages.iter().map(|m| m.text.as_str()).chain(questions))
    }

    /// Fails with `UnknownReference` for the first reference in `text` that leads nowhere.
    pub(super) fn check_references(&self, plans: &PlanMap, plan: &str, text: &str) -> Result<(), Error> {
        let mut added = AddedNodes::default();
        for piece in pieces(text) {
            if let Piece::Mention(mention) = piece
                && self.resolve_mention(plans, plan, &mention, &mut added)?.is_none()
            {
                return Err(Error::UnknownReference(mention));
            }
        }
        Ok(())
    }
}
