//! `cel impact`: which nodes of the model a code change touches, found through the files the
//! change edits, which symbols changed in those files, and which changed files no node covers.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use cel_core::{Id, Model, deserialize_cel};
use cel_extract::{
    Extraction, GitRenames, Hunk, LineRange, NameStatus, Ownership, Registry, SymbolChange, SymbolChangeKind,
    SymbolKind, diff_symbols,
};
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

/// A symbol of a changed file whose declaration differs between the two revisions. `lines` is
/// where the declaration sits (in the older file for a removed symbol) and `edited` the parts of it
/// the hunks touch. A pure deletion inside a symbol leaves no line to point at, so it is not listed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SymbolEdit {
    pub name: String,
    pub kind: SymbolKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines: Option<LineRange>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub edited: Vec<LineRange>,
    #[serde(flatten)]
    pub change: SymbolChangeKind,
}

impl SymbolEdit {
    /// `hunks` are those of the file holding the symbol.
    fn of(change: &SymbolChange, hunks: &[Hunk]) -> Self {
        let removed = change.change == SymbolChangeKind::Removed;
        let edited = change.lines.map_or_else(Vec::new, |span| {
            hunks
                .iter()
                .filter_map(|h| if removed { h.old_lines() } else { h.new_lines() })
                .filter(|r| r.overlaps(span))
                .map(|r| LineRange { start: r.start.max(span.start), end: r.end.min(span.end) })
                .collect()
        });
        Self {
            name: change.name.clone(),
            kind: change.kind,
            lines: change.lines,
            edited,
            change: change.change.clone(),
        }
    }
}

impl SymbolEdit {
    fn label(&self) -> String {
        let head = match &self.change {
            SymbolChangeKind::Added => format!("+ {}", self.name),
            SymbolChangeKind::Removed => format!("- {}", self.name),
            SymbolChangeKind::Changed => format!("~ {}", self.name),
            SymbolChangeKind::Renamed { from } => format!("r {from} -> {}", self.name),
        };
        let Some(lines) = self.lines else {
            return head;
        };
        let edits_shown = matches!(self.change, SymbolChangeKind::Changed | SymbolChangeKind::Renamed { .. });
        if !edits_shown || self.edited.is_empty() {
            return format!("{head} {}", range_label(lines));
        }
        let edited: Vec<String> = self.edited.iter().map(|r| range_label(*r)).collect();
        format!("{head} {} (edited {})", range_label(lines), edited.join(", "))
    }
}

/// One changed file. `from` is the old path of a rename or copy. `symbols` lists the symbols the
/// extractors see change in it; it stays empty for files they do not read and for a file that
/// only moved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FileChange {
    pub path: String,
    pub status: ChangeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub symbols: Vec<SymbolEdit>,
    /// The changed line ranges, in git's `-U0` terms; empty for a file that only moved or whose
    /// contents git does not diff.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hunks: Vec<Hunk>,
    /// No node's refs name this file; it is listed under the nodes nearest to it, which anchor
    /// in the closest enclosing directory that has any.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub home: bool,
}

impl FileChange {
    fn label(&self) -> String {
        let near = if self.home { " (nearby)" } else { "" };
        match &self.from {
            Some(from) => format!("{} {from} -> {}{near}", self.status.letter(), self.path),
            None => format!("{} {}{near}", self.status.letter(), self.path),
        }
    }

    /// The file line, its changed line ranges, then one indented line per changed symbol.
    fn render(&self, text: &mut String) {
        let _ = writeln!(text, "  {}", self.label());
        if !self.hunks.is_empty() {
            let _ = writeln!(text, "      lines {}", hunks_label(&self.hunks));
        }
        for symbol in &self.symbols {
            let _ = writeln!(text, "      {}", symbol.label());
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

fn range_label(range: LineRange) -> String {
    if range.start == range.end { range.start.to_string() } else { format!("{}-{}", range.start, range.end) }
}

/// `3-5, 9, del 12-14`: the lines written, then the lines a pure deletion removed.
fn hunks_label(hunks: &[Hunk]) -> String {
    let span = |start: u32, end: u32| range_label(LineRange { start, end });
    hunks
        .iter()
        .filter_map(|h| match (h.new_lines(), h.old_lines()) {
            (Some(new), _) => Some(span(new.start, new.end)),
            (None, Some(old)) => Some(format!("del {}", span(old.start, old.end))),
            (None, None) => None,
        })
        .collect::<Vec<_>>()
        .join(", ")
}

impl From<NameStatus> for FileChange {
    fn from(status: NameStatus) -> Self {
        let plain =
            |path, status| FileChange { path, status, from: None, symbols: Vec::new(), hunks: Vec::new(), home: false };
        match status {
            NameStatus::Added(path) => plain(path, ChangeStatus::Added),
            NameStatus::Modified(path) => plain(path, ChangeStatus::Modified),
            NameStatus::Deleted(path) => plain(path, ChangeStatus::Deleted),
            NameStatus::TypeChanged(path) => plain(path, ChangeStatus::TypeChanged),
            NameStatus::Renamed(rename) => FileChange {
                path: rename.to,
                status: ChangeStatus::Renamed,
                from: Some(rename.from),
                symbols: Vec::new(),
                hunks: Vec::new(),
                home: false,
            },
            NameStatus::Copied { from, to, .. } => FileChange {
                path: to,
                status: ChangeStatus::Copied,
                from: Some(from),
                symbols: Vec::new(),
                hunks: Vec::new(),
                home: false,
            },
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
                file.render(&mut text);
            }
        }
        if !self.unmapped.is_empty() {
            text.push_str("\nunmapped (no node covers these):\n");
            for file in &self.unmapped {
                file.render(&mut text);
            }
        }
        text
    }
}

/// The code at one revision and who owns its files.
struct Side {
    extraction: Extraction,
    ownership: Ownership,
}

impl Side {
    /// Extracts the code at `rev` and resolves `model`'s refs against it, also covering `paths`.
    fn at(repo: &Repo, rev: &str, model: &Model, paths: Vec<String>, reporter: &Reporter) -> Result<Self, Error> {
        let extraction = extract_at(repo, rev, &Registry::standard(), reporter)?;
        let refs = model.nodes.values().flat_map(|n| n.code_refs.iter().map(move |r| (&n.id, r)));
        let ownership = Ownership::build_covering(&extraction, paths, refs);
        Ok(Self { extraction, ownership })
    }

    fn owners(&self, path: &str) -> Vec<Id> {
        self.ownership.owners_of(path).cloned().collect()
    }

    fn home(&self, path: &str) -> Vec<Id> {
        self.ownership.home_of(path)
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
    let git = GitRenames::with_config(repo.toplevel(), repo.git_config().clone());
    let mut changes: Vec<FileChange> = git.changes(&base_name, head)?.into_iter().map(FileChange::from).collect();

    if changes.is_empty() {
        return Ok(ImpactReport { base: base_name, head: head.to_string(), nodes: Vec::new(), unmapped: Vec::new() });
    }
    for change in &mut changes {
        let paths: Vec<&str> = change.from.iter().map(String::as_str).chain([change.path.as_str()]).collect();
        change.hunks = git.hunks(&base_name, head, &paths)?;
    }
    let base_model = model_at(repo, &base_name)?.map_or_else(Model::new, |loaded| loaded.model);
    let head_paths = changes.iter().filter(|c| c.status != ChangeStatus::Deleted).map(|c| c.path.clone()).collect();
    let base_paths = changes.iter().filter_map(FileChange::base_path).map(str::to_string).collect();
    let head_side = Side::at(repo, head, &head_model, head_paths, reporter)?;
    let base_side = Side::at(repo, &base_name, &base_model, base_paths, reporter)?;

    let mut touched: BTreeMap<Id, Vec<FileChange>> = BTreeMap::new();
    let mut unmapped: Vec<FileChange> = Vec::new();
    let mut base_names: BTreeMap<Id, String> = BTreeMap::new();
    // Who a change belongs to, best claim first: a node naming the file in the head, one naming it
    // in the base (a deleted file, where a renamed one came from), then the nodes nearest to it in
    // the head and in the base.
    let deleted = |change: &FileChange| change.status == ChangeStatus::Deleted;
    let attribute = |change: &FileChange| -> (Vec<Id>, bool) {
        let in_head = |lookup: &dyn Fn(&Side, &str) -> Vec<Id>| match deleted(change) {
            true => Vec::new(),
            false => lookup(&head_side, &change.path),
        };
        let in_base = |lookup: &dyn Fn(&Side, &str) -> Vec<Id>| {
            change.base_path().map(|path| lookup(&base_side, path)).unwrap_or_default()
        };
        let direct = [in_head(&Side::owners), in_base(&Side::owners)];
        if let Some(owners) = direct.into_iter().find(|owners| !owners.is_empty()) {
            return (owners, false);
        }
        let near = [in_head(&Side::home), in_base(&Side::home)];
        (near.into_iter().find(|owners| !owners.is_empty()).unwrap_or_default(), true)
    };
    for change in &changes {
        let (owners, home) = attribute(change);
        if owners.is_empty() {
            if scope.allows(&change.path) {
                unmapped.push(change.clone());
            }
            continue;
        }
        let file = FileChange { home, ..change.clone() };
        for owner in owners {
            if let Some(node) = base_model.nodes.get(&owner) {
                base_names.entry(owner.clone()).or_insert_with(|| node.name.clone());
            }
            touched.entry(owner).or_default().push(file.clone());
        }
    }

    // Only a one-file module that git reports as renamed can be followed across the move.
    let moved: BTreeMap<String, String> = changes
        .iter()
        .filter(|c| c.status == ChangeStatus::Renamed)
        .filter_map(|c| Some((c.from.clone()?, c.path.clone())))
        .collect();
    let symbol_changes = diff_symbols(&base_side.extraction, &head_side.extraction, &moved);
    let attach = |file: &mut FileChange| {
        let symbols = symbol_changes.iter().filter(|s| s.is_in_file(&file.path));
        file.symbols = symbols.map(|s| SymbolEdit::of(s, &file.hunks)).collect();
    };

    unmapped.sort_by(|a, b| a.path.cmp(&b.path));
    unmapped.iter_mut().for_each(attach);
    let nodes = touched
        .into_iter()
        .map(|(id, mut files)| {
            files.sort_by(|a, b| a.path.cmp(&b.path));
            files.iter_mut().for_each(attach);
            let name = head_model
                .nodes
                .get(&id)
                .map(|n| n.name.clone())
                .or_else(|| base_names.remove(&id))
                .unwrap_or_default();
            NodeImpact { node: format!("node:{id}"), name, files }
        })
        .collect();
    Ok(ImpactReport { base: base_name, head: head.to_string(), nodes, unmapped })
}
