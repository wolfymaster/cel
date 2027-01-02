//! Sending a drafted layer to the project's repository as a new branch, for a model that is kept with
//! the code: there the diagram changes when that branch is merged, which a person does on the host.

use std::fmt;
use std::str::FromStr;
use std::sync::PoisonError;

use cel_core::{Change, Clock, Diff, Element, Entropy, LifecycleState, Model, Ref, deserialize_cel, diff};

use crate::app::App;
use crate::error::Error;
use crate::event::AppChange;
use crate::promote::{Promotion, files_with_model, is_promotable};
use crate::repo::GitRepo;
use crate::ssh_keys::is_ssh;
use crate::store::{LayerRecord, Services};
use crate::watcher::DefaultBranchCell;

/// Every branch made here starts with this, so a person sees where it came from.
const BRANCH_PREFIX: &str = "cel/";
/// Enough of the model's hash to tell two versions of one layer apart.
const VERSION_CHARS: usize = 8;

/// Who the commits made here are by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitAuthor {
    name: String,
    email: String,
}

impl FromStr for CommitAuthor {
    type Err = Error;

    /// Reads `Name <email>`, as git writes it.
    fn from_str(text: &str) -> Result<Self, Error> {
        let invalid = || Error::InvalidConfig("the commit author must look like: Name <email@example.com>");
        let (name, rest) = text.trim().split_once('<').ok_or_else(invalid)?;
        let (name, email) = (name.trim(), rest.strip_suffix('>').ok_or_else(invalid)?.trim());
        let breaks_a_commit =
            |part: &str| part.is_empty() || part.contains(|c: char| c.is_control() || "<>".contains(c));
        if breaks_a_commit(name) || breaks_a_commit(email) || email.contains(char::is_whitespace) {
            return Err(invalid());
        }
        Ok(Self { name: name.to_owned(), email: email.to_owned() })
    }
}

impl fmt::Display for CommitAuthor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} <{}>", self.name, self.email)
    }
}

/// How layers are pushed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushConfig {
    pub author: CommitAuthor,
    /// Where to push to when that is not where the project is pulled from. Absent means `origin`, if
    /// that has an ssh address.
    pub address: Option<String>,
}

/// A layer as it was last pushed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushedLayer {
    pub branch: String,
    /// The page on the host that opens a pull request for the branch, when the host named one.
    pub link: Option<String>,
    /// The layer's changes as each push had them, oldest first: any of the branches may be the one merged.
    pub sent: Vec<Diff>,
    /// Every element of `sent` as the model had it before the last push that had it.
    pub replaced: Diff,
}

/// Whether the model has every change of `changes`.
fn holds<'a>(model: &Model, changes: impl IntoIterator<Item = (&'a Ref, &'a Change)>) -> bool {
    changes.into_iter().all(|(reference, change)| match (reference, &change.after) {
        (Ref::Node(id), Some(Element::Node(node))) => model.nodes.get(id) == Some(node),
        (Ref::Edge(id), Some(Element::Edge(edge))) => model.edges.get(id) == Some(edge),
        (Ref::Machine(id), Some(Element::Machine(machine))) => model.machines.get(id) == Some(machine),
        (Ref::Node(id), None) => !model.nodes.contains_key(id),
        (Ref::Edge(id), None) => !model.edges.contains_key(id),
        (Ref::Machine(id), None) => !model.machines.contains_key(id),
        (_, Some(_)) => false,
    })
}

/// Whether `model` moved on from what was pushed of the layer: it was edited before its branch was merged,
/// or changed since. Pushing the layer again would undo that. Nothing is newer while the model is as it was
/// before the pushes, or as one of them left it.
fn supersedes(model: &Model, record: &LayerRecord) -> bool {
    let Some(PushedLayer { sent, replaced, .. }) = &record.pushed else {
        return false;
    };
    let is_as_left_by = |push: Option<&Diff>| {
        let relevant = replaced.iter().filter(|(reference, _)| record.changes.contains_key(*reference));
        let expected = relevant
            .map(|(reference, before)| (reference, push.and_then(|sent| sent.get(reference)).unwrap_or(before)));
        holds(model, expected)
    };
    !is_as_left_by(None) && !sent.iter().any(|push| is_as_left_by(Some(push)))
}

/// Whether `link` may be offered as the page that opens a pull request.
pub(crate) fn is_page_link(link: &str) -> bool {
    link.starts_with("https://") && !link.contains(|c: char| c.is_whitespace() || c.is_control())
}

/// Pushes layers of one project. Obtained from `RepoWatcher::layer_pusher`.
pub struct LayerPusher {
    repo: GitRepo,
    author: CommitAuthor,
    address: String,
    services: Services,
    default_branch: DefaultBranchCell,
}

impl LayerPusher {
    /// `None` when there is nowhere to push to: no address is configured and `origin` has no ssh one.
    pub(crate) fn new(
        repo: GitRepo,
        config: &PushConfig,
        services: Services,
        default_branch: DefaultBranchCell,
    ) -> Result<Option<Self>, Error> {
        let address = match &config.address {
            Some(address) => Some(address.clone()),
            None => repo.origin_url()?.filter(|url| is_ssh(url)),
        };
        let author = config.author.clone();
        Ok(address.map(|address| Self { repo, author, address, services, default_branch }))
    }

    /// Commits the layer on top of `origin`'s default branch as last fetched, and pushes that commit to
    /// a branch of its own. The branch is named after what it holds, so a changed layer gets another
    /// branch, and pushing the same one again finds the branch there and leaves it as it is.
    fn push(&self, promotion: &Promotion) -> Result<PushedLayer, Error> {
        let LayerRecord { name: layer, changes, pushed: last, .. } = promotion.record();
        let default = self.default_branch.read().unwrap_or_else(PoisonError::into_inner).clone();
        let (default, parent) = self.repo.origin_branch(Some(&default.ok_or(Error::NoDefaultBranch)?))?;
        let tree = self.repo.cel_tree(&parent)?.ok_or(Error::NoStoredModel { branch: default })?;
        let files = self.repo.read_cel(&tree)?;
        let model = deserialize_cel(&files)?.cel.model;
        let folded = promotion.fold(&model)?;
        let (files, touched) = files_with_model(&files, &model, &folded)?;
        if touched.is_empty() {
            return Err(Error::NothingToPush { layer: layer.to_owned() });
        }
        if supersedes(&model, promotion.record()) {
            return Err(Error::LayerSuperseded { layer: layer.to_owned() });
        }
        let message = format!("docs: update the cel diagram\n\nApplies the layer {layer}.");
        let author = self.author.to_string();
        let (commit, version) =
            self.repo.commit_cel_onto(&parent, &files, &author, self.services.now_millis(), &message)?;
        let version = &version[..VERSION_CHARS];
        let branch = format!("{BRANCH_PREFIX}{layer}-{version}");
        let reference = format!("refs/heads/{branch}");
        let refspec = format!("{commit}:{reference}");
        let named = match self.repo.push_refspecs(&self.address, &[(&reference, None)], &[refspec]) {
            Ok(said) => link_naming(&said, version),
            Err(Error::StalePush { .. }) => None,
            Err(error) => {
                let reason = match error {
                    Error::GitFailed { stderr, .. } => stderr,
                    other => other.to_string(),
                };
                return Err(Error::LayerNotPushed { layer: layer.to_owned(), reason });
            }
        };
        // A host names the page only when the branch is new to it.
        let link = named.or_else(|| last.clone().filter(|last| last.branch == branch)?.link);
        let (mut sent, mut replaced) = last.clone().map(|last| (last.sent, last.replaced)).unwrap_or_default();
        if !sent.contains(changes) {
            sent.push(changes.clone());
        }
        // What the model had already counts as replaced by itself, so a later change to it is noticed.
        replaced.extend(changes.clone());
        replaced.extend(diff(&folded, &model));
        Ok(PushedLayer { branch, link, sent, replaced })
    }
}

/// The first https address in what the host `said` that names the branch, by the `version` in its name.
/// Hosts print other addresses too, which are not where the pull request is opened.
fn link_naming(said: &str, version: &str) -> Option<String> {
    said.split_whitespace().find(|word| is_page_link(word) && word.contains(version)).map(str::to_owned)
}

impl<C: Clock + Clone, E: Entropy> App<C, E> {
    /// Whether `push_layer` would be tried for the layer, for offering it.
    pub(crate) fn offers_push(&self, record: &LayerRecord) -> bool {
        self.pusher.is_some() && is_promotable(record) && !self.base_holds(record) && !self.is_superseded(record)
    }

    /// Whether the base has every change of the layer already, as it does once the branch the layer was
    /// pushed as is merged. A layer without changes never counts: nothing says it arrived.
    pub(crate) fn base_holds(&self, record: &LayerRecord) -> bool {
        let base = self.base.read().unwrap_or_else(PoisonError::into_inner);
        !record.changes.is_empty() && holds(&base.model, &record.changes)
    }

    pub(crate) fn is_superseded(&self, record: &LayerRecord) -> bool {
        supersedes(&self.base.read().unwrap_or_else(PoisonError::into_inner).model, record)
    }

    /// Pushes a drafted layer to a new branch of the project's repository and says which. The layer
    /// stays open: `promote` closes it once the branch is merged. Blocks on the network. Fails like
    /// `promotion` and `Promotion::fold`, with `PushNotSetUp`, with `NothingToPush` when the default
    /// branch has the changes already, with `LayerSuperseded` when it has newer ones, and with
    /// `LayerNotPushed` when the host could not be reached or refused.
    pub fn push_layer(&self, name: &str) -> Result<PushedLayer, Error> {
        let pusher = self.pusher.as_ref().ok_or(Error::PushNotSetUp)?;
        let promotion = self
            .promotion(name)?
            .ok_or_else(|| Error::LayerTerminal { layer: name.to_owned(), state: LifecycleState::Merged })?;
        let pushed = pusher.push(&promotion)?;
        self.write_aside(name, AppChange::LayerPushed, |record| {
            Ok(((), LayerRecord { pushed: Some(pushed.clone()), ..record.clone() }))
        })?;
        Ok(pushed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_commit_author_cases() {
        for (text, expected) in [
            ("Ada Lovelace <ada@example.com>", Some("Ada Lovelace <ada@example.com>")),
            ("  Ada  < ada@example.com > ", Some("Ada <ada@example.com>")),
            ("ada@example.com", None),
            ("<ada@example.com>", None),
            ("Ada <>", None),
            ("Ada <a b>", None),
            ("Ada <a@b> x", None),
            ("Ada <a@b>\ncommitter Eve <e@b>", None),
            ("Ada\nEve <a@b>", None),
        ] {
            assert_eq!(text.parse::<CommitAuthor>().ok().map(|a| a.to_string()).as_deref(), expected, "{text:?}");
        }
    }

    #[test]
    fn test_link_naming_takes_the_address_that_opens_the_pull_request() {
        for (said, expected) in [
            (
                "remote: 3 warnings, visit: https://h.test/o/r/security\nremote: Create a pull request by visiting:\n\
                 remote:      https://h.test/o/r/pull/new/cel/x-abcd1234        \nTo git@h.test:o/r.git",
                Some("https://h.test/o/r/pull/new/cel/x-abcd1234"),
            ),
            (
                "remote: https://h.test/o/r/-/merge_requests/new?source_branch=cel%2Fx-abcd1234",
                Some("https://h.test/o/r/-/merge_requests/new?source_branch=cel%2Fx-abcd1234"),
            ),
            ("remote: javascript:alert(1)//abcd1234 http://h.test/abcd1234", None),
            ("remote: visit https://h.test/o/r/security", None),
            ("", None),
        ] {
            assert_eq!(link_naming(said, "abcd1234").as_deref(), expected, "{said}");
        }
    }
}
