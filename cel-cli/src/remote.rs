//! The commands that choose a model store and move models between stores and remotes: `backend`,
//! `pull`, `push`, `status`, `delete-model`, `force-unlock`, `export` and `import`. The work is
//! cel-app's (`Syncer`, the stores, `set_store_choice`); this module turns it into command line
//! behaviour.
//!
//! Text from a remote or a store location is untrusted: it is shown through `tame`, which keeps
//! control characters off the terminal.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use cel_app::{
    BackendId, BranchName, ChoiceFile, ConfigOrigin, Deletion, ElementConflict, Expected, Freshness, LayerListing,
    LayerRecord, LocalDirStore, LockId, LockInfo, LockMode, ModelAt, ModelStore, PlanDocument, PlanDocuments,
    PlanStore, PullOutcome, PullReport, PushOutcome, RecordStanding, RecordsAdvance, ResolvedStore, Serial, StateMeta,
    Status, StoreEnv, StoreRegistry, StoreSpec, StoredModel, SyncState, Syncer, WriteRequest, display_location,
    layer_of, load_store_choice, record_label, set_store_choice,
};
use cel_rules::EngineRegistry;
use serde_json::{Value, json};

use crate::error::Error;
use crate::exit::{EXIT_FINDINGS, EXIT_OK};
use crate::plans::open_plans;
use crate::repo::Repo;
use crate::report::Reporter;
use crate::{print_json, print_text};

/// Hex digits of a commit id shown to a person.
const SHORT_COMMIT_LEN: usize = 8;

/// `text` with control characters replaced, so a hostile remote cannot move the cursor or retitle
/// the terminal through a lock owner or a conflict target.
fn tame(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { '?' } else { c }).collect()
}

fn show_spec(spec: &StoreSpec, home: Option<&Path>) -> String {
    if spec.location().is_empty() {
        spec.backend().to_owned()
    } else {
        tame(&format!("{}:{}", spec.backend(), display_location(spec.location(), home)))
    }
}

fn show_path(path: &Path, home: Option<&Path>) -> String {
    tame(&display_location(&path.display().to_string(), home))
}

fn open_store(repo: &Repo, resolved: &ResolvedStore) -> Result<std::sync::Arc<dyn ModelStore>, Error> {
    Ok(StoreRegistry::builtin().open(
        &resolved.spec,
        repo.cel_repo().clone(),
        resolved.working_copy.clone(),
        repo.store_config().clone(),
        repo.services().clone(),
    )?)
}

/// What `backend show` prints: the choice, where it came from and what the store can do. A store
/// that does not open is reported, with exit 1, after the facts that do not need it.
pub fn backend_show(
    repo: &Repo,
    store_flag: Option<&StoreSpec>,
    repo_flag: bool,
    env: &StoreEnv,
    out: &mut dyn Write,
    reporter: &Reporter,
) -> Result<u8, Error> {
    let resolved = &if repo_flag {
        ResolvedStore {
            spec: StoreSpec::new(BackendId::IN_REPO.as_str(), "")?,
            origin: ConfigOrigin::Flag,
            working_copy: None,
        }
    } else {
        load_store_choice(store_flag, repo.cel_repo(), env)?
    };
    let home = env.home.as_deref();
    let origin = match &resolved.origin {
        ConfigOrigin::Flag => "the --store or --repo flag".to_owned(),
        ConfigOrigin::ProjectFile(path) => format!("the project's cel.toml ({})", show_path(path, home)),
        ConfigOrigin::UserFile(path) => format!("your stores.toml ({})", show_path(path, home)),
        ConfigOrigin::Default => "the default: the project's own .cel/".to_owned(),
    };
    let mut text = format!("store: {}\nchosen by: {origin}\n", show_spec(&resolved.spec, home));
    if let Some(copy) = &resolved.working_copy {
        text.push_str(&format!("working copy: {}\n", show_path(copy, home)));
    }
    let opened = open_store(repo, resolved);
    if let Ok(store) = &opened {
        let (locks, remote) = match store.remote() {
            Some(remote) => match remote.lock_mode() {
                LockMode::Atomic => ("atomic (a ref update is the lock; nothing to clear)", "yes"),
                LockMode::Explicit => ("explicit (locks expire; force-unlock clears one)", "yes"),
            },
            None => ("none (nothing is shared)", "no"),
        };
        text.push_str(&format!("locks: {locks}\nremote: {remote}\n"));
    }
    print_text(out, &text)?;
    match opened {
        Ok(_) => Ok(EXIT_OK),
        Err(e) => {
            reporter.error(&format!("the store does not open: {e}"));
            Ok(EXIT_FINDINGS)
        }
    }
}

/// Records `spec_text` as this project's store, after checking it names a backend that opens.
pub fn backend_set(
    repo: &Repo,
    spec_text: &str,
    committed: bool,
    env: &StoreEnv,
    out: &mut dyn Write,
) -> Result<u8, Error> {
    let spec: StoreSpec = spec_text.parse()?;
    if spec.backend() == BackendId::HIDDEN_REFS.as_str() && !spec.location().is_empty() {
        let remotes = repo.git_text(&["remote"])?;
        if !remotes.lines().any(|name| name == spec.location()) {
            return Err(Error::Usage(format!("the project has no remote named {}", tame(spec.location()))));
        }
    }
    let resolved = load_store_choice(Some(&spec), repo.cel_repo(), env)?;
    open_store(repo, &resolved)?;
    let file = if committed { ChoiceFile::Project } else { ChoiceFile::User };
    let path = set_store_choice(file, &spec, repo.cel_repo(), env)?;
    let line = format!(
        "store set to {} in {}\n",
        show_spec(&spec, env.home.as_deref()),
        show_path(&path, env.home.as_deref())
    );
    print_text(out, &line)?;
    Ok(EXIT_OK)
}

/// Runs `work` with a `Syncer` over the repository's store and the branch commands work on.
fn with_syncer<T>(
    repo: &Repo,
    owner: &str,
    work: impl FnOnce(&Syncer<'_>, &BranchName) -> Result<T, Error>,
) -> Result<T, Error> {
    let engines = EngineRegistry::with_defaults()?;
    let branch = repo.working_branch()?;
    let syncer = Syncer::new(
        repo.store().as_ref(),
        repo.cel_repo(),
        repo.services(),
        repo.store_config(),
        &engines,
        repo.narration(),
        owner,
    );
    work(&syncer, &branch)
}

fn conflict_line(conflict: &ElementConflict) -> String {
    format!("  {} (you {}, the remote {})", tame(&conflict.target.to_string()), conflict.ours, conflict.theirs)
}

/// What a sync did to layer records: merged ones, what the merges decided, and the ones that
/// stay as each side has them.
fn record_lines(records: &RecordsAdvance) -> String {
    let mut text = String::new();
    for name in &records.merged {
        text.push_str(&format!("merged {}\n", tame(&record_label(name))));
    }
    for note in &records.notes {
        text.push_str(&format!("{}\n", tame(&note.to_string())));
    }
    for (name, reason) in &records.diverged {
        text.push_str(&format!(
            "{} changed on both sides and was left as it is: {reason}\n",
            tame(&record_label(name))
        ));
    }
    text
}

/// One line per branch the fetch could not bring in.
fn branches_unfetched_lines(failed: &[(BranchName, String)]) -> String {
    failed
        .iter()
        .map(|(branch, why)| {
            format!(
                "warning: the remote's {} could not be fetched and is shown as last seen: {}\n",
                tame(branch.as_str()),
                tame(why)
            )
        })
        .collect()
}

/// One line per record the fetch could not bring in.
fn records_unfetched_lines(failed: &[(String, String)]) -> String {
    failed
        .iter()
        .map(|(record, why)| {
            format!(
                "warning: the remote's {} could not be fetched and is shown as last seen: {}\n",
                tame(&record_label(record)),
                tame(why)
            )
        })
        .collect()
}

fn conflict_lines(conflicts: &[ElementConflict]) -> String {
    conflicts.iter().map(|c| conflict_line(c) + "\n").collect()
}

pub fn pull(repo: &Repo, owner: &str, theirs: bool, out: &mut dyn Write) -> Result<u8, Error> {
    let (branch, report) =
        with_syncer(repo, owner, |syncer, branch| Ok((branch.clone(), syncer.pull(branch, theirs)?)))?;
    print_text(out, &render_pull(&branch, &report))?;
    Ok(if report.conflicts.is_empty() { EXIT_OK } else { EXIT_FINDINGS })
}

fn render_pull(branch: &BranchName, report: &PullReport) -> String {
    let what = match report.outcome {
        PullOutcome::UpToDate => "already up to date",
        PullOutcome::Adopted => "took the remote's model",
        PullOutcome::Merged => "merged the remote's changes into yours",
        PullOutcome::Deleted => "the remote deleted this model, and so did the pull",
        PullOutcome::KeptLocal => "the remote deleted this model, but yours has changes: it stays, local only",
        PullOutcome::StaysDeleted => "deleted here, and it stays deleted: the next push removes it from the remote",
        PullOutcome::Restored => "deleted here, but the remote changed it meanwhile: the remote's version is back",
    };
    let mut text = format!("pull {branch}: {what}\n");
    for violation in &report.new_violations {
        text.push_str(&format!("new rule violation: {} {}\n", violation.rule, tame(&violation.message)));
    }
    text.push_str(&record_lines(&report.records));
    if let Some(failed) = &report.records_failed {
        text.push_str(&format!("layer records could not be brought in: {}\n", tame(failed)));
    }
    text.push_str(&branches_unfetched_lines(&report.branches_unfetched));
    text.push_str(&records_unfetched_lines(&report.records_unfetched));
    if !report.conflicts.is_empty() {
        text.push_str(&format!(
            "{} conflict(s), your version kept; push is blocked until they are resolved:\n{}",
            report.conflicts.len(),
            conflict_lines(&report.conflicts)
        ));
        text.push_str(
            "resolve with `cel pull --theirs` (take the remote's), or export, edit and `cel import --replace`\n",
        );
    }
    text
}

pub fn push(repo: &Repo, owner: &str, out: &mut dyn Write) -> Result<u8, Error> {
    with_syncer(repo, owner, |syncer, branch| {
        let status = syncer.status(branch, false, None)?;
        if !status.conflicts.is_empty() {
            let text = format!(
                "push {branch}: blocked by {} unresolved conflict(s):\n{}resolve them with `cel pull --theirs`, or export, edit and `cel import --replace`\n",
                status.conflicts.len(),
                conflict_lines(&status.conflicts)
            );
            print_text(out, &text)?;
            return Ok(EXIT_FINDINGS);
        }
        let report = syncer.push(branch)?;
        let what = match report.outcome {
            PushOutcome::Pushed => "pushed",
            PushOutcome::UpToDate => "the remote already has this model",
            PushOutcome::Deleted => "deleted the remote's model",
        };
        let mut text = format!("push {branch}: {what}\n");
        let layers = count_layers(&report.records_pushed);
        for (count, what) in
            [(layers, "layer record(s)"), (report.records_pushed.len() - layers, "plan(s) or release(s)")]
        {
            if count > 0 {
                text.push_str(&format!("pushed {count} {what} too\n"));
            }
        }
        text.push_str(&record_lines(&report.records));
        if let Some(failed) = &report.records_failed {
            text.push_str(&format!("layer records could not be brought in: {}\n", tame(failed)));
        }
        for warning in &report.warnings {
            text.push_str(&format!("warning: {}\n", tame(warning)));
        }
        text.push_str(&branches_unfetched_lines(&report.branches_unfetched));
        text.push_str(&records_unfetched_lines(&report.records_unfetched));
        print_text(out, &text)?;
        Ok(EXIT_OK)
    })
}

fn sync_name(state: SyncState) -> &'static str {
    match state {
        SyncState::InSync => "in-sync",
        SyncState::Ahead => "ahead",
        SyncState::Behind => "behind",
        SyncState::Diverged => "diverged",
        SyncState::LocalOnly => "local-only",
        SyncState::RemoteOnly => "remote-only",
        SyncState::NotStored => "not-stored",
    }
}

fn sync_meaning(state: SyncState) -> &'static str {
    match state {
        SyncState::InSync => "the remote has the same model",
        SyncState::Ahead => "you changed the model; push publishes it",
        SyncState::Behind => "the remote changed the model; pull brings it in",
        SyncState::Diverged => "both sides changed; pull merges them",
        SyncState::LocalOnly => "the remote has no model for this branch; push publishes it",
        SyncState::RemoteOnly => "only the remote has a model for this branch; pull brings it in",
        SyncState::NotStored => {
            "no model is stored for this branch, here or as far as the last fetch saw; run `cel status --fetch` or `cel pull`"
        }
    }
}

fn freshness_json(freshness: &Freshness) -> Value {
    match freshness {
        Freshness::Current => json!({"state": "current"}),
        Freshness::Behind { commits } => json!({"state": "behind", "commits": commits}),
        Freshness::Rebased { equivalent } => json!({"state": "rebased", "equivalent": equivalent}),
        Freshness::ForeignProject => json!({"state": "foreign-project"}),
        Freshness::CommitMissing => json!({"state": "commit-missing"}),
        Freshness::NotInHistory => json!({"state": "not-in-history"}),
        Freshness::Shallow => json!({"state": "shallow"}),
    }
}

fn freshness_text(freshness: &Freshness) -> String {
    match freshness {
        Freshness::Current => "the model describes the code at HEAD".to_owned(),
        Freshness::Behind { commits } => format!("the code is {commits} commit(s) ahead of what the model describes"),
        Freshness::Rebased { equivalent } => {
            format!(
                "the model describes a commit that was rebased (now {})",
                equivalent.get(..SHORT_COMMIT_LEN).unwrap_or(equivalent)
            )
        }
        Freshness::ForeignProject => "the model describes another project".to_owned(),
        Freshness::CommitMissing => "the commit the model describes is not in this clone".to_owned(),
        Freshness::NotInHistory => "the commit the model describes is not in this branch's history".to_owned(),
        Freshness::Shallow => "this is a shallow clone: it cannot tell whether the model is current".to_owned(),
    }
}

fn lock_json(lock: &LockInfo) -> Value {
    json!({
        "id": lock.id.as_str(),
        "owner": lock.owner,
        "operation": lock.operation.to_string(),
        "created_ms": lock.created_ms,
        "expires_ms": lock.expires_ms,
    })
}

fn lock_mode_name(mode: LockMode) -> &'static str {
    match mode {
        LockMode::Atomic => "atomic",
        LockMode::Explicit => "explicit",
    }
}

fn status_json(branch: &BranchName, status: &Status) -> Value {
    json!({
        "branch": branch.as_str(),
        "sync": sync_name(status.sync),
        "freshness": status.freshness.as_ref().map(freshness_json),
        "lock": status.lock.as_ref().map(lock_json),
        "lock_mode": lock_mode_name(status.lock_mode),
        "conflicts": status.conflicts.iter().map(|c| json!({
            "target": c.target.to_string(),
            "ours": c.ours.to_string(),
            "theirs": c.theirs.to_string(),
        })).collect::<Vec<_>>(),
        "branches_unfetched": status.branches_unfetched.iter().map(|(branch, why)| json!({
            "branch": branch.as_str(),
            "reason": why,
        })).collect::<Vec<_>>(),
        "records_unfetched": status.records_unfetched.iter().map(|(record, why)| json!({
            "record": record,
            "reason": why,
        })).collect::<Vec<_>>(),
        "records": {
            "ahead": status.records.ahead,
            "behind": status.records.behind,
            "diverged": status.records.diverged,
        },
    })
}

fn render_status(branch: &BranchName, status: &Status, now_ms: u64) -> String {
    let mut text = format!("branch {branch}\nsync: {} ({})\n", sync_name(status.sync), sync_meaning(status.sync));
    if let Some(freshness) = &status.freshness {
        text.push_str(&format!("code: {}\n", freshness_text(freshness)));
    }
    match &status.lock {
        Some(lock) => text.push_str(&format!(
            "lock: held by {} for {} (id {}), {}s left\n",
            tame(&lock.owner),
            lock.operation,
            lock.id,
            lock.expires_ms.saturating_sub(now_ms) / 1000
        )),
        None => text.push_str(&format!("lock: none ({})\n", lock_mode_name(status.lock_mode))),
    }
    if status.conflicts.is_empty() {
        text.push_str("conflicts: none\n");
    } else {
        text.push_str(&format!("conflicts: {}\n{}", status.conflicts.len(), conflict_lines(&status.conflicts)));
    }
    text.push_str(&records_line(&status.records));
    text.push_str(&branches_unfetched_lines(&status.branches_unfetched));
    text.push_str(&records_unfetched_lines(&status.records_unfetched));
    text
}

fn count_layers(records: &[String]) -> usize {
    records.iter().filter(|record| layer_of(record).is_some()).count()
}

/// A line for the layer records and one for the plans and releases that are not level with the
/// remote; nothing when they all are.
fn records_line(records: &RecordStanding) -> String {
    let line = |title: &str, count: &dyn Fn(&[String]) -> usize, diverged: &str| {
        let groups = [
            (count(&records.ahead), "ahead (push sends them)"),
            (count(&records.behind), "behind (pull brings them in)"),
            (count(&records.diverged), diverged),
        ];
        let parts: Vec<String> =
            groups.iter().filter(|(count, _)| *count > 0).map(|(count, what)| format!("{count} {what}")).collect();
        if parts.is_empty() { String::new() } else { format!("{title}: {}\n", parts.join(", ")) }
    };
    line("layer records", &count_layers, "changed on both sides (pull merges them)")
        + &line(
            "plans and releases",
            &|records| records.len() - count_layers(records),
            "changed on both sides (each side keeps its own)",
        )
}

/// Offline unless `fetch`. Exit status is 0 whatever the state: it reports, it does not judge.
pub fn status(repo: &Repo, owner: &str, json: bool, fetch: bool, out: &mut dyn Write) -> Result<u8, Error> {
    let head = repo.code_head()?;
    let (branch, status) = with_syncer(repo, owner, |syncer, branch| {
        Ok((branch.clone(), syncer.status(branch, fetch, head.as_deref())?))
    })?;
    if json {
        print_json(out, &status_json(&branch, &status))?;
    } else {
        print_text(out, &render_status(&branch, &status, repo.services().now_millis()))?;
    }
    Ok(EXIT_OK)
}

pub fn delete_model(repo: &Repo, owner: &str, out: &mut dyn Write) -> Result<u8, Error> {
    if repo.store().tracks_checkout() {
        return Err(Error::Refused(
            "the in-repo store keeps the model in the working tree: delete .cel/ with git instead".to_owned(),
        ));
    }
    let (branch, deletion) = with_syncer(repo, owner, |syncer, branch| Ok((branch.clone(), syncer.delete(branch)?)))?;
    let line = match deletion {
        Deletion::LocalOnly => format!("deleted the model of {branch} here\n"),
        Deletion::PushPending => {
            format!("deleted the model of {branch} here; the next `cel push` deletes it on the remote\n")
        }
    };
    print_text(out, &line)?;
    Ok(EXIT_OK)
}

pub fn force_unlock(repo: &Repo, owner: &str, id: &str, out: &mut dyn Write) -> Result<u8, Error> {
    let id: LockId = id.parse()?;
    let cleared = with_syncer(repo, owner, |syncer, _| Ok(syncer.force_unlock(&id)?))?;
    let line = format!(
        "cleared lock {} on {}: held by {} for {}\n",
        cleared.id,
        cleared.branch,
        tame(&cleared.owner),
        cleared.operation
    );
    print_text(out, &line)?;
    Ok(EXIT_OK)
}

/// An absolute path for a directory the user named, relative to where the command runs.
fn absolute(dir: &Path) -> Result<PathBuf, Error> {
    std::path::absolute(dir).map_err(|source| Error::Io { path: dir.to_path_buf(), source })
}

fn open_local_dir(repo: &Repo, dir: &Path) -> Result<std::sync::Arc<dyn ModelStore>, Error> {
    let spec = StoreSpec::new(BackendId::LOCAL_DIR.as_str(), &dir.display().to_string())?;
    let resolved = ResolvedStore { spec, origin: ConfigOrigin::Flag, working_copy: None };
    open_store(repo, &resolved)
}

/// The branches of the repository's store that hold a model: what the store lists, plus the
/// working tree's own model for a store that keeps it there, which no commit lists yet.
fn model_branches(repo: &Repo) -> Result<BTreeSet<BranchName>, Error> {
    let mut branches: BTreeSet<BranchName> = repo.store().branches()?.into_iter().collect();
    if repo.store().tracks_checkout() {
        let working = repo.working_branch()?;
        if repo.store().read(&ModelAt::Working { branch: &working })?.is_some() {
            branches.insert(working);
        }
    }
    Ok(branches)
}

/// The branches whose model a command may change: for a store that tracks the checkout, only that one.
pub(crate) fn writable_branches(repo: &Repo) -> Result<BTreeSet<BranchName>, Error> {
    if !repo.store().tracks_checkout() {
        return model_branches(repo);
    }
    let working = repo.working_branch()?;
    Ok(model_branches(repo)?.into_iter().filter(|branch| *branch == working).collect())
}

pub(crate) fn read_branch(repo: &Repo, branch: &BranchName) -> Result<StoredModel, Error> {
    let at = if repo.store().tracks_checkout() && repo.working_branch()? == *branch {
        ModelAt::Working { branch }
    } else {
        ModelAt::Branch(branch)
    };
    repo.store().read(&at)?.ok_or_else(|| cel_app::Error::NoStoredModel { branch: branch.to_string() }.into())
}

pub fn export(repo: &Repo, dir: &Path, out: &mut dyn Write, reporter: &Reporter) -> Result<u8, Error> {
    let dir = absolute(dir)?;
    match fs::read_dir(&dir) {
        Ok(entries) => {
            if entries.count() > 0 {
                return Err(Error::Refused(format!("{} is not empty: export writes a new store", dir.display())));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => return Err(Error::Io { path: dir, source }),
    }
    // Built beside `dir` and renamed into place at the end, so a failure leaves nothing behind that
    // looks like a finished export.
    let parent = dir.parent().ok_or_else(|| Error::Usage(format!("{} has no parent directory", dir.display())))?;
    fs::create_dir_all(parent).map_err(|source| Error::Io { path: parent.to_path_buf(), source })?;
    let staging = parent.join(format!(".cel-export-{}", repo.services().lineage()?));
    let exported = write_export(repo, &staging, reporter);
    let finished = exported.and_then(|exported| {
        fs::rename(&staging, &dir).map_err(|source| Error::Io { path: dir.clone(), source })?;
        Ok(exported)
    });
    let exported = finished.inspect_err(|_| {
        // Best effort: the error being returned is the one worth reading, and the staging
        // directory is ours alone.
        let _ = fs::remove_dir_all(&staging);
    })?;
    print_text(
        out,
        &format!(
            "exported {} branch(es), {} layer record(s) and {} plan(s) or release(s) to {}\n",
            exported.branches,
            exported.records,
            exported.plans,
            dir.display()
        ),
    )?;
    if exported.unreadable.is_empty() {
        return Ok(EXIT_OK);
    }
    for name in &exported.unreadable {
        reporter.error(&format!("{name} was not exported"));
    }
    Ok(EXIT_FINDINGS)
}

/// What an export wrote, and what it had to leave behind.
struct Exported {
    branches: usize,
    records: usize,
    plans: usize,
    /// The layer records, plans and releases that could not be read.
    unreadable: Vec<String>,
}

fn write_export(repo: &Repo, staging: &Path, reporter: &Reporter) -> Result<Exported, Error> {
    let target = open_local_dir(repo, staging)?;
    // One lineage for every branch of a source that keeps none, so the copies belong together.
    let lineage = repo.services().lineage()?;
    let branches = model_branches(repo)?;
    for branch in &branches {
        let model = read_branch(repo, branch)?;
        let meta = match &model.meta {
            Some(meta) => meta.clone(),
            None => {
                StateMeta { lineage: lineage.clone(), serial: Serial::FIRST, describes: repo.describes_of(branch)? }
            }
        };
        target.write(&WriteRequest {
            branch,
            files: &model.files,
            meta: Some(&meta),
            expected: &Expected::Absent,
            merged_from: None,
            when_ms: repo.services().now_millis(),
        })?;
    }
    let listing = repo.store().layer_store()?.list()?;
    let mut unreadable = unreadable_records(&listing, reporter);
    let layers = target.layer_store()?;
    for record in &listing.records {
        layers.put(LayerRecord { version: 0, ..record.clone() })?;
    }
    let plans = open_plans(repo, reporter)?.documents()?;
    unreadable.extend(unreadable_plans(&plans, reporter));
    let target_plans = plans_of(target.as_ref())?;
    for document in &plans.documents {
        put_plan(&target_plans, document, None)?;
    }
    Ok(Exported { branches: branches.len(), records: listing.records.len(), plans: plans.documents.len(), unreadable })
}

/// The plans kept in `store` itself, without the ones of any git directory.
fn plans_of(store: &dyn ModelStore) -> Result<PlanStore, Error> {
    let dir = store.plans_dir()?;
    Ok(PlanStore::in_dir(dir.ok_or_else(|| Error::Refused("the export has no place for plans".to_owned()))?))
}

fn put_plan(plans: &PlanStore, document: &PlanDocument, expected: Option<&PlanDocument>) -> Result<(), Error> {
    if plans.put_document(document, expected)? {
        return Ok(());
    }
    Err(Error::Refused(format!("{} changed while it was being copied: run the command again", document.label())))
}

/// Warns of each plan and release of `plans` that could not be read, and returns what to call it.
fn unreadable_plans(plans: &PlanDocuments, reporter: &Reporter) -> Vec<String> {
    plans
        .unreadable
        .iter()
        .map(|(label, error)| {
            reporter.warn(&format!("{label} cannot be read: {}", tame(&error.to_string())));
            label.clone()
        })
        .collect()
}

/// Warns of each record of `listing` that could not be read, and returns what to call it.
fn unreadable_records(listing: &LayerListing, reporter: &Reporter) -> Vec<String> {
    listing
        .unreadable
        .iter()
        .map(|(name, error)| {
            let label = format!("layer record {}", tame(name));
            reporter.warn(&format!("{label} cannot be read: {error}"));
            label
        })
        .collect()
}

/// What an import does with one branch.
enum BranchPlan {
    Create,
    Replace(StoredModel),
    Same,
}

fn same_record(a: &LayerRecord, b: &LayerRecord) -> bool {
    LayerRecord { version: 0, ..a.clone() } == LayerRecord { version: 0, ..b.clone() }
}

pub fn import(
    repo: &Repo,
    owner: &str,
    dir: &Path,
    replace: bool,
    out: &mut dyn Write,
    reporter: &Reporter,
) -> Result<u8, Error> {
    let dir = absolute(dir)?;
    let source = LocalDirStore::open_existing(
        repo.cel_repo(),
        &dir.display().to_string(),
        repo.store_config().clone(),
        repo.services().clone(),
    )?;
    let source_branches = source.branches()?;
    let source_plans = plans_of(&source)?.documents()?;
    if source_branches.is_empty() && source_plans.documents.is_empty() {
        return Err(Error::Usage(format!("{} holds no model, plan or release to import", dir.display())));
    }
    let store = repo.store();
    let working = if store.tracks_checkout() { Some(repo.working_branch()?) } else { None };
    let mut plan = Vec::new();
    let mut refused = Vec::new();
    for branch in &source_branches {
        let incoming = source
            .read(&ModelAt::Branch(branch))?
            .ok_or_else(|| cel_app::Error::NoStoredModel { branch: branch.to_string() })?;
        if working.as_ref().is_some_and(|working| working != branch) {
            refused.push(format!(
                "{branch}: the {} store keeps only the checked-out branch's model in the working tree",
                store.backend()
            ));
            continue;
        }
        let existing = store.read(&ModelAt::Working { branch })?;
        match existing {
            None => plan.push((branch.clone(), incoming, BranchPlan::Create)),
            Some(found) if *found.files == *incoming.files => plan.push((branch.clone(), incoming, BranchPlan::Same)),
            Some(found) if replace => plan.push((branch.clone(), incoming, BranchPlan::Replace(found))),
            Some(_) => {
                refused.push(format!("{branch}: the store has a different model (use --replace to overwrite it)"))
            }
        }
    }
    let source_layers = source.layer_store()?.list()?;
    let mut skipped = unreadable_records(&source_layers, reporter);
    skipped.extend(unreadable_plans(&source_plans, reporter));
    let layers = store.layer_store()?;
    let mut layer_plan = Vec::new();
    for record in &source_layers.records {
        match layers.get(&record.name)? {
            None => layer_plan.push(LayerRecord { version: 0, ..record.clone() }),
            Some(found) if same_record(&found, record) => {}
            Some(found) if replace => layer_plan.push(LayerRecord { version: found.version, ..record.clone() }),
            Some(_) => {
                refused.push(format!("layer {}: the store has a different record (use --replace)", tame(&record.name)))
            }
        }
    }
    let plans = open_plans(repo, reporter)?;
    let mut documents = Vec::new();
    for document in source_plans.documents {
        match plans.namesake(&document)? {
            Some(found) if found == document => {}
            Some(_) if !replace => {
                refused.push(format!("{}: the store has a different one (use --replace)", document.label()));
            }
            found => documents.push((document, found)),
        }
    }
    if !refused.is_empty() {
        let list: String = refused.iter().map(|line| format!("\n  {line}")).collect();
        return Err(Error::Refused(format!("nothing was imported:{list}")));
    }
    let engines = EngineRegistry::with_defaults()?;
    let syncer = Syncer::new(
        store.as_ref(),
        repo.cel_repo(),
        repo.services(),
        repo.store_config(),
        &engines,
        repo.narration(),
        owner,
    );
    let mut landed = String::new();
    let applied = apply_import(repo, &syncer, plan, layer_plan, replace, &mut landed)
        .and_then(|()| import_plans(&plans, &documents, &mut landed));
    // What landed is shown even when a later step failed: the import is not atomic.
    print_text(out, &landed)?;
    applied?;
    for name in &skipped {
        reporter.error(&format!("{name} was not imported"));
    }
    Ok(if skipped.is_empty() { EXIT_OK } else { EXIT_FINDINGS })
}

/// Writes each planned branch and layer record, and notes in `landed` what was done as it goes.
fn apply_import(
    repo: &Repo,
    syncer: &Syncer<'_>,
    plan: Vec<(BranchName, StoredModel, BranchPlan)>,
    layer_plan: Vec<LayerRecord>,
    replace: bool,
    landed: &mut String,
) -> Result<(), Error> {
    let store = repo.store();
    let has_remote = store.remote().is_some();
    for (branch, incoming, how) in plan {
        let existing = match how {
            BranchPlan::Same => {
                // Importing what is already here with --replace is how "keep mine" settles the
                // conflicts of a pull.
                let settled = if replace && has_remote { syncer.resolve(&branch)? } else { 0 };
                match settled {
                    0 => landed.push_str(&format!("{branch}: unchanged\n")),
                    n => landed.push_str(&format!("{branch}: unchanged, {n} conflict(s) marked resolved\n")),
                }
                continue;
            }
            BranchPlan::Create => None,
            BranchPlan::Replace(found) => Some(found),
        };
        write_imported(repo, &branch, &incoming, existing.as_ref())?;
        let verb = if existing.is_some() { "replaced" } else { "created" };
        landed.push_str(&format!("{branch}: {verb}\n"));
        if existing.is_some() && has_remote {
            syncer.resolve(&branch)?;
        }
    }
    let layers = store.layer_store()?;
    for record in layer_plan {
        let name = record.name.clone();
        layers.put(record)?;
        landed.push_str(&format!("layer {}: stored\n", tame(&name)));
    }
    Ok(())
}

/// Stores each document in place of what was found under its name, and notes it in `landed`.
fn import_plans(
    plans: &PlanStore,
    documents: &[(PlanDocument, Option<PlanDocument>)],
    landed: &mut String,
) -> Result<(), Error> {
    for (document, found) in documents {
        put_plan(plans, document, found.as_ref())?;
        let verb = if found.is_some() { "replaced" } else { "created" };
        landed.push_str(&format!("{}: {verb}\n", document.label()));
    }
    Ok(())
}

/// Stores `incoming` as a new local version of `branch`: the lineage of what is stored (else the
/// import's), a serial above both, and the code head the branch has here.
fn write_imported(
    repo: &Repo,
    branch: &BranchName,
    incoming: &StoredModel,
    existing: Option<&StoredModel>,
) -> Result<(), Error> {
    let meta = if repo.store().keeps_meta() {
        let kept = existing.and_then(|found| found.meta.as_ref());
        let lineage =
            kept.or(incoming.meta.as_ref()).map_or_else(|| repo.services().lineage(), |m| Ok(m.lineage.clone()))?;
        let serial = [kept, incoming.meta.as_ref()].into_iter().flatten().map(|m| m.serial).max();
        let serial = serial.map_or(Ok(Serial::FIRST), Serial::next)?;
        Some(StateMeta { lineage, serial, describes: repo.describes_of(branch)? })
    } else {
        None
    };
    let expected = existing.map_or(Expected::Absent, |found| Expected::At(found.revision.clone()));
    repo.store().write(&WriteRequest {
        branch,
        files: &incoming.files,
        meta: meta.as_ref(),
        expected: &expected,
        merged_from: None,
        when_ms: repo.services().now_millis(),
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use cel_app::{DivergedReason, MergeNote, RecordNote, Unmergeable};

    use super::*;

    #[test]
    fn test_record_lines_name_merged_records_notes_and_reasons() {
        let records = RecordsAdvance {
            advanced: vec!["layers/quiet".to_owned()],
            merged: vec!["drafts/plan".to_owned()],
            diverged: vec![(
                "drafts/stuck".to_owned(),
                DivergedReason::Unmergeable(Unmergeable::StateChangedOnBothSides),
            )],
            notes: vec![RecordNote {
                record: "drafts/plan".to_owned(),
                note: MergeNote::OverLimit { count: 9, limit: 8 },
            }],
        };
        assert_eq!(
            record_lines(&records),
            "merged layer record drafts/plan\n\
             layer record drafts/plan: 9 annotations, over the limit of 8; none were dropped\n\
             layer record drafts/stuck changed on both sides and was left as it is: both sides moved the lifecycle state to different values\n"
        );
        assert_eq!(record_lines(&RecordsAdvance::default()), "");
    }

    #[test]
    fn test_records_unfetched_lines_name_each_record_and_its_reason() {
        let failed = vec![("drafts/plan".to_owned(), "the server said no".to_owned())];
        assert_eq!(
            records_unfetched_lines(&failed),
            "warning: the remote's layer record drafts/plan could not be fetched and is shown as last seen: the server said no\n"
        );
        assert_eq!(records_unfetched_lines(&[]), "");
    }
}
