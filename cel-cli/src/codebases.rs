//! `cel codebases`: the repositories a project is made of, and turning a project of one repository
//! into one of several.

use std::io::Write;

use cel_app::{CelFiles, Expected, LayerRecord, PlanStore, StateMeta, StoredModel, WriteRequest, check_store_place};
use cel_core::{Cel, Codebase, add_codebase, deserialize_cel, name_codebase, serialize_cel};

use crate::cli::{CodebasesAddArgs, CodebasesCommand};
use crate::error::Error;
use crate::exit::EXIT_OK;
use crate::plans::open_plans;
use crate::print_text;
use crate::remote;
use crate::repo::Repo;
use crate::report::Reporter;

/// Where backups go, under the git directory the plans are in.
const BACKUPS_DIR: &str = "cel/backups";

pub fn run(repo: &Repo, command: &CodebasesCommand, out: &mut dyn Write, reporter: &Reporter) -> Result<u8, Error> {
    match command {
        CodebasesCommand::List => list(repo, out),
        CodebasesCommand::Add(args) => add(repo, args, out, reporter),
    }
}

fn list(repo: &Repo, out: &mut dyn Write) -> Result<u8, Error> {
    let cel = load(&repo.working_cel()?.ok_or_else(|| Error::NoCel(repo.toplevel().display().to_string()))?)?;
    let listed = cel.manifest.as_ref().map(|m| m.codebases()).unwrap_or_default();
    let line = |c: &Codebase| {
        let folder = c.folder.as_ref().map(|folder| format!("  folder {folder}")).unwrap_or_default();
        let branch = c.default_branch.as_ref().map(|branch| format!("  branch {branch}")).unwrap_or_default();
        format!("{}  {}{folder}{branch}\n", c.name, c.repo)
    };
    let text = match listed {
        [] => "the project is one repository and lists no codebases\n".to_owned(),
        _ => listed.iter().map(line).collect(),
    };
    print_text(out, &text)?;
    Ok(EXIT_OK)
}

fn load(files: &CelFiles) -> Result<Cel, Error> {
    Ok(deserialize_cel(files)?.cel)
}

/// The project's own repository as the codebase it has been so far.
fn current(repo: &Repo, cel: &Cel, name: Option<&str>) -> Result<Codebase, Error> {
    let project = cel.manifest.as_ref().ok_or(cel_core::Error::MissingManifest)?.project();
    let origin = repo.cel_repo().origin_url()?.ok_or_else(|| {
        Error::Usage("this repository has no remote named origin, so the project cannot say where its code is".into())
    })?;
    Ok(Codebase {
        name: name.unwrap_or(&project.name).to_owned(),
        repo: origin,
        default_branch: project.default_branch.clone(),
        folder: None,
        description: String::new(),
    })
}

/// One branch's model to rewrite.
struct Rewrite {
    branch: cel_app::BranchName,
    stored: StoredModel,
    files: CelFiles,
}

/// The branch's model with `added` listed; `None` when it has it already.
fn rewrite(stored: &StoredModel, current: &Codebase, added: &Codebase) -> Result<Option<CelFiles>, Error> {
    let mut cel = load(&stored.files)?;
    let before = serialize_cel(&cel)?;
    add_codebase(&mut cel, current, added)?;
    let mut files = CelFiles::clone(&stored.files);
    // Only what changed, so every other file stays byte for byte as it was.
    files.extend(serialize_cel(&cel)?.into_iter().filter(|(path, text)| before.get(path) != Some(text)));
    Ok((files != *stored.files).then_some(files))
}

/// Everything is worked out and checked, then backed up, then written with the models last: until its
/// model is written a branch still has one codebase, so a run that was cut short can be repeated.
fn add(repo: &Repo, args: &CodebasesAddArgs, out: &mut dyn Write, reporter: &Reporter) -> Result<u8, Error> {
    let added = Codebase {
        name: args.name.clone(),
        repo: args.repo_url.clone(),
        default_branch: args.default_branch.clone(),
        folder: args.folder.clone(),
        description: args.description.clone().unwrap_or_default(),
    };
    let mut only = None;
    let mut rewrites = Vec::new();
    for branch in remote::writable_branches(repo)? {
        let stored = remote::read_branch(repo, &branch)?;
        let cel = load(&stored.files)?;
        let listed = cel.manifest.as_ref().map(|m| m.codebases().to_vec()).unwrap_or_default();
        let current = match listed.first() {
            Some(first) => first.clone(),
            None => current(repo, &cel, args.current.as_deref())?,
        };
        let Some(files) = rewrite(&stored, &current, &added)? else { continue };
        if let Some(manifest) = &load(&files)?.manifest {
            check_store_place(&**repo.store(), manifest)?;
        }
        if listed.len() <= 1 {
            only = Some(current.name);
        }
        rewrites.push(Rewrite { branch, stored, files });
    }
    if rewrites.is_empty() {
        print_text(out, &format!("{} is listed already\n", args.name))?;
        return Ok(EXIT_OK);
    }

    let common = repo.cel_repo().common_git_dir()?;
    let plans = open_plans(repo, reporter)?;
    let backup = common.join(BACKUPS_DIR).join(format!("{}-before-{}", repo.services().now_millis(), added.name));
    if remote::export(repo, &backup.join("store"), &mut std::io::sink(), reporter)? != EXIT_OK {
        return Err(Error::Refused(
            "nothing was changed: a layer record cannot be read, so it cannot be backed up".into(),
        ));
    }
    let saved = PlanStore::in_dir(backup.join("plans"));
    let kept = plans.list()?;
    kept.iter().try_for_each(|plan| saved.create(plan))?;
    reporter.note(&format!("backup written to {}", backup.display()));

    if let Some(only) = &only {
        name_in_layers(repo, only)?;
        for plan in &kept {
            plans.modify(&plan.name, |plan| {
                let mut plan = plan.clone();
                for reference in plan.nodes.iter_mut().flat_map(|node| &mut node.refs) {
                    reference.codebase.get_or_insert_with(|| only.clone());
                }
                Ok(plan)
            })?;
        }
    }
    let branches = rewrites.len();
    for Rewrite { branch, stored, files } in rewrites {
        // The model says the same about the same commit, so what it describes stays.
        let meta = match stored.meta {
            Some(meta) => Some(StateMeta { serial: meta.serial.next()?, ..meta }),
            None => None,
        };
        repo.store().write(&WriteRequest {
            branch: &branch,
            files: &files,
            meta: meta.as_ref(),
            expected: &Expected::At(stored.revision),
            merged_from: None,
            when_ms: repo.services().now_millis(),
        })?;
    }
    let mut text = format!("added {} to the model of {branches} branch(es)\n", added.name);
    if let Some(only) = &only {
        text.push_str(&format!("references that named no codebase now say {only}\n"));
    }
    if repo.store().remote().is_some() {
        text.push_str("run cel push on each branch to share it\n");
    }
    print_text(out, &text)?;
    Ok(EXIT_OK)
}

fn name_in_layers(repo: &Repo, codebase: &str) -> Result<(), Error> {
    let store = repo.store().layer_store()?;
    for record in store.list()?.records {
        let mut named: LayerRecord = record.clone();
        for element in named.changes.values_mut().filter_map(|change| change.after.as_mut()) {
            name_codebase(element, codebase);
        }
        if named != record {
            store.put(named)?;
        }
    }
    Ok(())
}
