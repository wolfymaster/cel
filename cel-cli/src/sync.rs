//! `cel sync`: after the default branch moves, re-resolves every node's code refs over the
//! git history since the last synced commit, and optionally rewrites the refs that moved.

use std::path::PathBuf;

use cel_core::{CodeRef, CodeScope, Id, Manifest, Model, deserialize_cel};
use cel_extract::{
    AnchoredRef, CounterIds, DriftStatus, ElementKey, Extraction, GitRenames, IdMap, IdSource, ReconcileConfig,
    Registry, RenameSource, actionable, anchor, check_drift, reconcile,
};
use serde::{Deserialize, Serialize, Serializer};

use crate::check::ref_label;
use crate::error::Error;
use crate::filter::has_glob_chars;
use crate::repo::{Repo, WorkingModel};
use crate::report::Reporter;
use cel_app::{scopes_in, write_atomic};

/// Version of the sync state file layout.
pub const SYNC_FORMAT_VERSION: u32 = 1;
const SYNC_PATH: &[&str] = &["cel", "sync.json"];
/// First id handed to elements that appear after the baseline. Baseline ids count up from 1, so
/// a start this far out cannot meet them for any repository that fits in memory.
const FRESH_ID_START: u64 = 1 << 40;
/// Length of a SHA-1 and a SHA-256 object id in hex.
const OBJECT_ID_HEX_LENGTHS: [usize; 2] = [40, 64];

/// The last commit the model was brought up to date with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncState {
    pub format_version: u32,
    pub synced_commit: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncStatus {
    /// Still where it was, but the symbol's body changed.
    Drifted,
    /// The anchored element lives elsewhere now.
    Moved,
    /// The ref now names a different set of elements than it was anchored to.
    Ambiguous,
    /// The anchored element is gone.
    Missing,
    /// The ref cannot be evaluated.
    Invalid,
}

impl SyncStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SyncStatus::Drifted => "drifted",
            SyncStatus::Moved => "moved",
            SyncStatus::Ambiguous => "ambiguous",
            SyncStatus::Missing => "missing",
            SyncStatus::Invalid => "invalid",
        }
    }
}

impl Serialize for SyncStatus {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SyncEntry {
    pub node: String,
    pub code_ref: CodeRef,
    pub status: SyncStatus,
    /// Where a moved ref went.
    pub targets: Vec<CodeRef>,
    /// A moved ref the extractor is not sure about; never applied.
    pub probable: bool,
    /// The ref was rewritten to its single target.
    pub applied: bool,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SyncReport {
    pub from: String,
    pub to: String,
    /// No earlier sync was recorded, so HEAD was taken as the baseline and nothing was rewritten.
    pub first_run: bool,
    /// Whether HEAD was recorded as the new baseline by this run.
    pub baseline_advanced: bool,
    pub checked: usize,
    /// Refs no registered extractor covers (no extracted language), or that matched no element at `from`.
    pub unchecked: Vec<String>,
    /// Refs into codebases that are in other repositories; `sync` there checks them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub elsewhere: Vec<String>,
    pub entries: Vec<SyncEntry>,
}

impl SyncReport {
    /// True when a ref is missing, ambiguous or cannot be evaluated: it needs a human, so the
    /// command exits 1.
    pub fn has_unresolved(&self) -> bool {
        self.entries
            .iter()
            .any(|e| matches!(e.status, SyncStatus::Missing | SyncStatus::Ambiguous | SyncStatus::Invalid))
    }

    pub fn render_text(&self) -> String {
        let mut text = format!("synced {}..{}: {} refs checked", self.from, self.to, self.checked);
        if self.first_run {
            text.push_str(" (first run: recorded HEAD, nothing rewritten)");
        }
        text.push('\n');
        for entry in &self.entries {
            text.push_str(&format!("{} {} {}", entry.status.as_str(), entry.node, ref_label(&entry.code_ref)));
            if let [only] = entry.targets.as_slice() {
                text.push_str(&format!(" -> {}", ref_label(only)));
            }
            if let Some(detail) = &entry.detail {
                text.push_str(&format!(" ({detail})"));
            }
            if entry.probable {
                text.push_str(" (probable)");
            }
            if entry.applied {
                text.push_str(" (rewritten)");
            }
            text.push('\n');
        }
        if !self.unchecked.is_empty() {
            text.push_str(&format!("{} refs not covered by the extractor\n", self.unchecked.len()));
        }
        if !self.elsewhere.is_empty() {
            text.push_str(&format!("{} refs into codebases of other repositories not checked\n", self.elsewhere.len()));
        }
        if !self.baseline_advanced && !self.first_run {
            text.push_str("baseline not advanced: unresolved refs remain\n");
        }
        text
    }
}

fn state_path(repo: &Repo) -> PathBuf {
    SYNC_PATH.iter().fold(repo.git_dir().to_path_buf(), |path, part| path.join(part))
}

fn is_object_id(text: &str) -> bool {
    OBJECT_ID_HEX_LENGTHS.contains(&text.len()) && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The recorded baseline, checked: the file must parse, name a full object id, and that commit
/// must still exist in the repository.
fn load_state(repo: &Repo) -> Result<Option<SyncState>, Error> {
    let path = state_path(repo);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(Error::Io { path, source }),
    };
    let state: SyncState =
        serde_json::from_str(&text).map_err(|source| Error::BadJson { path: path.display().to_string(), source })?;
    let reset = format!("delete {} to start over", path.display());
    if state.format_version != SYNC_FORMAT_VERSION {
        return Err(Error::BadSyncState(format!("format_version {} is not supported; {reset}", state.format_version)));
    }
    if !is_object_id(&state.synced_commit) {
        return Err(Error::BadSyncState(format!(
            "synced_commit {:?} is not a full object id; {reset}",
            state.synced_commit
        )));
    }
    match repo.cel_repo().resolve_commit(&state.synced_commit) {
        Ok(_) => Ok(Some(state)),
        Err(cel_app::Error::GitFailed { .. }) => Err(Error::BadSyncState(format!(
            "the synced commit {} is no longer in this repository (history was rewritten or pruned); {reset}",
            state.synced_commit
        ))),
        Err(other) => Err(other.into()),
    }
}

fn store_state(repo: &Repo, commit: &str) -> Result<(), Error> {
    let state = SyncState { format_version: SYNC_FORMAT_VERSION, synced_commit: commit.to_string() };
    let text = format!("{}\n", serde_json::to_string_pretty(&state)?);
    Ok(write_atomic(&state_path(repo), text.as_bytes())?)
}

/// The extraction, across every registered language, of the tree committed at `commit`.
pub(crate) fn extract_at(
    repo: &Repo,
    commit: &str,
    registry: &Registry,
    reporter: &Reporter,
) -> Result<Extraction, Error> {
    let code = cel_app::extract_at(repo.cel_repo(), commit, registry)?;
    for warning in &code.warnings {
        reporter.warn(warning);
    }
    Ok(code.extraction)
}

fn assign_ids(extraction: &Extraction) -> Result<IdMap, Error> {
    let mut ids = IdMap::new();
    let mut source = CounterIds::starting_at(1);
    for module in &extraction.modules {
        ids.insert(ElementKey::module(module), source.next_id()?);
    }
    for symbol in &extraction.symbols {
        ids.insert(ElementKey::symbol(&symbol.module, &symbol.name), source.next_id()?);
    }
    Ok(ids)
}

struct NodeRef {
    node: Id,
    index: usize,
    code_ref: CodeRef,
    /// `code_ref` with the path this repository has.
    here: CodeRef,
}

/// The ref that names the file `target` of this repository as `from`, a ref that moved there, would:
/// in the same codebase when it is still in it, else in another of `scopes`. `None` when no codebase
/// holds the file.
fn ref_to(target: &CodeRef, from: &NodeRef, scopes: &[CodeScope]) -> Option<CodeRef> {
    let stays = |scope: &&CodeScope| scope.in_repository(&from.code_ref).is_some();
    let named = |scope: &CodeScope, codebase: Option<&str>| {
        let path = scope.path_of(&target.path)?.to_owned();
        Some(CodeRef { codebase: codebase.map(str::to_owned), path, symbol: target.symbol.clone() })
    };
    let same = scopes.iter().find(stays).and_then(|scope| named(scope, from.code_ref.codebase.as_deref()));
    same.or_else(|| scopes.iter().find_map(|scope| named(scope, scope.codebase())))
}

/// The one new location a moved ref may be rewritten to. Only a move that is certain qualifies:
/// the ref was anchored to a single element, that element went to a single place, and the
/// extractor did not flag the match as probable.
pub fn rewrite_target(status: &DriftStatus, anchor_count: usize) -> Option<CodeRef> {
    match status {
        DriftStatus::Moved { targets, probable: false } if anchor_count == 1 && targets.len() == 1 => {
            targets.first().cloned()
        }
        _ => None,
    }
}

fn entry(
    node_ref: &NodeRef,
    status: SyncStatus,
    targets: Vec<CodeRef>,
    probable: bool,
    detail: Option<String>,
) -> SyncEntry {
    SyncEntry {
        node: format!("node:{}", node_ref.node),
        code_ref: node_ref.code_ref.clone(),
        status,
        targets,
        probable,
        applied: false,
        detail,
    }
}

/// Brings the model's code refs up to date with HEAD. `apply` rewrites refs with exactly one
/// certain new location. The baseline moves to HEAD on the first run, and afterwards only on an
/// `apply` run that leaves nothing unresolved; otherwise the same report keeps coming until the
/// refs are fixed.
pub fn sync(repo: &Repo, apply: bool, reporter: &Reporter) -> Result<SyncReport, Error> {
    let head = repo.head()?.ok_or(Error::NoCommits)?;
    let stored = repo.working_model()?.ok_or_else(|| Error::NoCel(repo.toplevel().display().to_string()))?;
    let cel = deserialize_cel(&stored.files)?.cel;
    let listed = cel.manifest.as_ref().map(Manifest::codebases).unwrap_or_default();
    let scopes = scopes_in(repo.cel_repo(), listed)?;
    if scopes.is_empty() {
        return Err(Error::NoCodebaseHere(listed.iter().map(|codebase| codebase.name.clone()).collect()));
    }
    let mut model = cel.model;

    let (from, first_run) = match load_state(repo)? {
        Some(state) => (state.synced_commit, false),
        None => (head.clone(), true),
    };
    if apply && first_run {
        reporter.warn("first sync only records HEAD as the baseline; --apply has no effect yet");
    }

    let mut elsewhere = Vec::new();
    let mut refs: Vec<NodeRef> = Vec::new();
    for node in model.nodes.values() {
        for (index, code_ref) in node.code_refs.iter().enumerate() {
            match scopes.iter().find_map(|scope| scope.in_repository(code_ref)) {
                Some(here) => refs.push(NodeRef { node: node.id.clone(), index, code_ref: code_ref.clone(), here }),
                None => elsewhere.push(format!("node:{} {}", node.id, ref_label(code_ref))),
            }
        }
    }
    elsewhere.sort();

    let registry = Registry::standard();
    let prev = extract_at(repo, &from, &registry, reporter)?;
    let next = if from == head { prev.clone() } else { extract_at(repo, &head, &registry, reporter)? };
    let prev_ids = assign_ids(&prev)?;
    let renames = if from == head {
        Vec::new()
    } else {
        GitRenames::with_config(repo.toplevel(), repo.git_config().clone()).renames(&from, &head)?
    };
    let reconciled = reconcile(
        &prev,
        &prev_ids,
        &next,
        &renames,
        &ReconcileConfig::default(),
        &mut CounterIds::starting_at(FRESH_ID_START),
    )?;

    let mut unchecked = Vec::new();
    let mut anchored: Vec<(&NodeRef, AnchoredRef)> = Vec::new();
    let mut entries: Vec<SyncEntry> = Vec::new();
    for node_ref in &refs {
        let label = format!("node:{} {}", node_ref.node, ref_label(&node_ref.code_ref));
        let path = &node_ref.here.path;
        let extractable = registry.spec_for_source(path).is_some()
            || prev.sources.contains_key(path)
            || next.sources.contains_key(path);
        if !extractable && !has_glob_chars(path) {
            unchecked.push(label);
            continue;
        }
        match anchor(&prev_ids, &prev, node_ref.here.clone()) {
            Ok(a) if a.anchors.is_empty() => unchecked.push(label),
            Ok(a) => anchored.push((node_ref, a)),
            Err(e) => entries.push(entry(node_ref, SyncStatus::Invalid, Vec::new(), false, Some(e.to_string()))),
        }
    }
    let only_refs: Vec<AnchoredRef> = anchored.iter().map(|(_, a)| a.clone()).collect();
    let drift = check_drift(&reconciled.ids, &next, &only_refs, &reconciled.events);
    let mut rewrites: Vec<(Id, usize, CodeRef)> = Vec::new();
    for (i, status) in actionable(&drift) {
        let (node_ref, a) = &anchored[i];
        let built = match status {
            DriftStatus::Ok => continue,
            DriftStatus::Drifted => entry(node_ref, SyncStatus::Drifted, Vec::new(), false, None),
            DriftStatus::Moved { targets, probable } => {
                let named: Option<Vec<CodeRef>> = targets.iter().map(|t| ref_to(t, node_ref, &scopes)).collect();
                let lost =
                    named.is_none().then(|| "moved out of every listed codebase; path in the repository".to_owned());
                let mut moved =
                    entry(node_ref, SyncStatus::Moved, named.unwrap_or_else(|| targets.clone()), *probable, lost);
                let target = rewrite_target(status, a.anchors.len()).and_then(|t| ref_to(&t, node_ref, &scopes));
                if let Some(target) = target {
                    moved.applied = apply && !first_run;
                    rewrites.push((node_ref.node.clone(), node_ref.index, target));
                }
                moved
            }
            DriftStatus::Ambiguous { found, anchored } => entry(
                node_ref,
                SyncStatus::Ambiguous,
                Vec::new(),
                false,
                Some(format!("now resolves to {found} elements, was anchored to {anchored}")),
            ),
            DriftStatus::Missing { merged_into } => entry(
                node_ref,
                SyncStatus::Missing,
                Vec::new(),
                false,
                merged_into.as_ref().map(|key| format!("merged into {key}")),
            ),
            DriftStatus::Invalid { reason } => {
                entry(node_ref, SyncStatus::Invalid, Vec::new(), false, Some(reason.clone()))
            }
        };
        entries.push(built);
    }
    entries.sort_by(|a, b| {
        (&a.node, &a.code_ref.path, &a.code_ref.symbol, a.status.as_str()).cmp(&(
            &b.node,
            &b.code_ref.path,
            &b.code_ref.symbol,
            b.status.as_str(),
        ))
    });
    unchecked.sort();

    if apply && !first_run {
        write_rewrites(repo, &stored, &mut model, &rewrites)?;
    }
    let baseline_advanced = first_run || (apply && entries.iter().all(|e| e.applied));
    if baseline_advanced {
        store_state(repo, &head)?;
    }
    Ok(SyncReport {
        from,
        to: head,
        first_run,
        baseline_advanced,
        checked: anchored.len(),
        unchecked,
        elsewhere,
        entries,
    })
}

/// Stores the model with the moved code refs rewritten; only the node files that changed are
/// written, so every other file stays byte for byte as it was.
fn write_rewrites(
    repo: &Repo,
    stored: &WorkingModel,
    model: &mut Model,
    rewrites: &[(Id, usize, CodeRef)],
) -> Result<(), Error> {
    let before = model.clone();
    for (node, index, target) in rewrites {
        if let Some(slot) = model.nodes.get_mut(node).and_then(|node| node.code_refs.get_mut(*index)) {
            *slot = target.clone();
        }
    }
    repo.write_cel(stored, &before, model)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(path: &str) -> CodeRef {
        CodeRef { codebase: None, path: path.into(), symbol: String::new() }
    }

    #[test]
    fn test_rewrite_target_only_for_certain_single_moves() {
        let moved = |targets: Vec<CodeRef>, probable: bool| DriftStatus::Moved { targets, probable };
        let cases: [(&str, DriftStatus, usize, Option<CodeRef>); 9] = [
            ("certain single move", moved(vec![target("b.ts")], false), 1, Some(target("b.ts"))),
            ("probable move", moved(vec![target("b.ts")], true), 1, None),
            ("two targets", moved(vec![target("b.ts"), target("c.ts")], false), 1, None),
            ("anchored to two elements", moved(vec![target("b.ts")], false), 2, None),
            ("no target", moved(vec![], false), 1, None),
            ("ambiguous", DriftStatus::Ambiguous { found: 2, anchored: 1 }, 1, None),
            ("missing", DriftStatus::Missing { merged_into: None }, 1, None),
            ("drifted", DriftStatus::Drifted, 1, None),
            ("invalid", DriftStatus::Invalid { reason: "x".into() }, 1, None),
        ];
        for (name, status, anchors, want) in cases {
            assert_eq!(rewrite_target(&status, anchors), want, "{name}");
        }
    }

    #[test]
    fn test_is_object_id_table() {
        let sha1 = "a".repeat(40);
        let sha256 = "0".repeat(64);
        for (text, want) in [
            (sha1.as_str(), true),
            (sha256.as_str(), true),
            ("abc", false),
            ("HEAD", false),
            ("--upload-pack=x", false),
            (&"A".repeat(40), false),
        ] {
            assert_eq!(is_object_id(text), want, "{text}");
        }
    }
}
