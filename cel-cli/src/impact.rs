//! `cel impact`: which nodes of the model a code change touches, found through the files the
//! change edits, and which changed files no node covers.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use cel_core::{Id, Model, deserialize_cel};
use cel_extract::{GitRenames, NameStatus, Ownership, Registry};
use serde::Serialize;

use crate::error::Error;
use crate::filter::PathFilter;
use crate::repo::Repo;
use crate::report::Reporter;
use crate::sync::extract_at;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
}

impl ChangeStatus {
    /// The letter `git diff --name-status` uses.
    fn letter(self) -> char {
        match self {
            ChangeStatus::Added => 'A',
            ChangeStatus::Modified => 'M',
            ChangeStatus::Deleted => 'D',
            ChangeStatus::Renamed => 'R',
            ChangeStatus::Copied => 'C',
            ChangeStatus::TypeChanged => 'T',
        }
    }
}

/// One changed file. `from` is the old path of a rename or copy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FileChange {
    pub path: String,
    pub status: ChangeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

impl FileChange {
    fn label(&self) -> String {
        match &self.from {
            Some(from) => format!("{} {from} -> {}", self.status.letter(), self.path),
            None => format!("{} {}", self.status.letter(), self.path),
        }
    }

    /// The path to look the change up under in the base revision, when the head does not know it:
    /// a deleted file, or where a renamed or copied file came from.
    fn base_path(&self) -> Option<&str> {
        match self.status {
            ChangeStatus::Deleted => Some(&self.path),
            ChangeStatus::Renamed | ChangeStatus::Copied => self.from.as_deref(),
            ChangeStatus::Added | ChangeStatus::Modified | ChangeStatus::TypeChanged => None,
        }
    }
}

impl From<NameStatus> for FileChange {
    fn from(status: NameStatus) -> Self {
        let plain = |path, status| FileChange { path, status, from: None };
        match status {
            NameStatus::Added(path) => plain(path, ChangeStatus::Added),
            NameStatus::Modified(path) => plain(path, ChangeStatus::Modified),
            NameStatus::Deleted(path) => plain(path, ChangeStatus::Deleted),
            NameStatus::TypeChanged(path) => plain(path, ChangeStatus::TypeChanged),
            NameStatus::Renamed(rename) => {
                FileChange { path: rename.to, status: ChangeStatus::Renamed, from: Some(rename.from) }
            }
            NameStatus::Copied { from, to, .. } => {
                FileChange { path: to, status: ChangeStatus::Copied, from: Some(from) }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NodeImpact {
    pub node: String,
    pub name: String,
    pub files: Vec<FileChange>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ImpactReport {
    pub base: String,
    pub head: String,
    /// Nodes owning at least one changed file, sorted by id.
    pub nodes: Vec<NodeImpact>,
    /// Changed files inside the manifest's extract scope that no node covers, sorted by path.
    pub unmapped: Vec<FileChange>,
}

impl ImpactReport {
    pub fn render_text(&self) -> String {
        let mut text = String::new();
        let _ = writeln!(
            text,
            "{}..{}: {} nodes touched, {} unmapped files",
            self.base,
            self.head,
            self.nodes.len(),
            self.unmapped.len()
        );
        for node in &self.nodes {
            let _ = writeln!(text, "\n{} {}", node.node, node.name);
            for file in &node.files {
                let _ = writeln!(text, "  {}", file.label());
            }
        }
        if !self.unmapped.is_empty() {
            text.push_str("\nunmapped (no node covers these):\n");
            for file in &self.unmapped {
                let _ = writeln!(text, "  {}", file.label());
            }
        }
        text
    }
}

/// The owners of paths at one revision.
struct Side {
    ownership: Ownership,
}

impl Side {
    /// Extracts the code at `rev` and resolves `model`'s refs against it, also covering `paths`.
    fn at(repo: &Repo, rev: &str, model: &Model, paths: Vec<String>, reporter: &Reporter) -> Result<Self, Error> {
        let extraction = extract_at(repo, rev, &Registry::standard(), reporter)?;
        let refs = model.nodes.values().flat_map(|n| n.code_refs.iter().map(move |r| (&n.id, r)));
        Ok(Self { ownership: Ownership::build_covering(&extraction, paths, refs) })
    }

    fn owners(&self, path: &str) -> Vec<Id> {
        self.ownership.owners_of(path).cloned().collect()
    }
}

/// The model committed at a revision, with what its manifest says about scope and the base.
struct Loaded {
    model: Model,
    scope: PathFilter,
    default_branch: Option<String>,
}

/// The model committed at `rev`; `None` when the revision has none.
fn model_at(repo: &Repo, rev: &str) -> Result<Option<Loaded>, Error> {
    let Some(files) = repo.cel_at(rev)? else {
        return Ok(None);
    };
    let cel = deserialize_cel(&files)?.cel;
    let (scope, default_branch) = match &cel.manifest {
        Some(m) => (PathFilter::new(&m.extract().include, &m.extract().exclude)?, m.project().default_branch.clone()),
        None => (PathFilter::allow_all(), None),
    };
    Ok(Some(Loaded { model: cel.model, scope, default_branch }))
}

/// What the code change from `base` to `head` touches in the model at `head`. A deleted file, or
/// the old path of a renamed one that no node covers any more, is looked up in the model at
/// `base`. With no `base`, the default branch is the base.
pub fn impact_revisions(
    repo: &Repo,
    base: Option<&str>,
    head: &str,
    reporter: &Reporter,
) -> Result<ImpactReport, Error> {
    let Loaded { model: head_model, scope, default_branch } =
        model_at(repo, head)?.ok_or_else(|| Error::NoCel(format!("revision {head}")))?;
    let base_name = match base {
        Some(name) => name.to_string(),
        None => repo.cel_repo().default_branch(default_branch.as_deref(), None)?,
    };
    let changes: Vec<FileChange> = GitRenames::with_config(repo.toplevel(), repo.git_config().clone())
        .changes(&base_name, head)?
        .into_iter()
        .map(FileChange::from)
        .collect();

    let mut touched: BTreeMap<Id, Vec<FileChange>> = BTreeMap::new();
    let mut at_base: Vec<&FileChange> = Vec::new();
    let head_paths: Vec<String> =
        changes.iter().filter(|c| c.status != ChangeStatus::Deleted).map(|c| c.path.clone()).collect();
    let head_side =
        if head_paths.is_empty() { None } else { Some(Side::at(repo, head, &head_model, head_paths, reporter)?) };
    for change in &changes {
        let owners =
            head_side.as_ref().filter(|_| change.status != ChangeStatus::Deleted).map(|s| s.owners(&change.path));
        match owners {
            Some(owners) if !owners.is_empty() => {
                for owner in owners {
                    touched.entry(owner).or_default().push(change.clone());
                }
            }
            _ => at_base.push(change),
        }
    }

    let mut unmapped: Vec<FileChange> = Vec::new();
    let base_lookups: Vec<String> = at_base.iter().filter_map(|c| c.base_path()).map(str::to_string).collect();
    let base_model =
        if base_lookups.is_empty() { None } else { model_at(repo, &base_name)?.map(|loaded| loaded.model) };
    let base_side = match &base_model {
        Some(model) => Some(Side::at(repo, &base_name, model, base_lookups, reporter)?),
        None => None,
    };
    let mut names: BTreeMap<Id, String> = BTreeMap::new();
    for change in at_base {
        let owners = match (&base_side, change.base_path()) {
            (Some(side), Some(path)) => side.owners(path),
            _ => Vec::new(),
        };
        if owners.is_empty() {
            if scope.allows(&change.path) {
                unmapped.push(change.clone());
            }
            continue;
        }
        for owner in owners {
            if let Some(node) = base_model.as_ref().and_then(|m| m.nodes.get(&owner)) {
                names.entry(owner.clone()).or_insert_with(|| node.name.clone());
            }
            touched.entry(owner).or_default().push(change.clone());
        }
    }

    unmapped.sort_by(|a, b| a.path.cmp(&b.path));
    let nodes = touched
        .into_iter()
        .map(|(id, mut files)| {
            files.sort_by(|a, b| a.path.cmp(&b.path));
            let name =
                head_model.nodes.get(&id).map(|n| n.name.clone()).or_else(|| names.remove(&id)).unwrap_or_default();
            NodeImpact { node: format!("node:{id}"), name, files }
        })
        .collect();
    Ok(ImpactReport { base: base_name, head: head.to_string(), nodes, unmapped })
}
