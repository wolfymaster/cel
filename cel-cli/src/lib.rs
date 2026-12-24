//! The `cel` command line tool as a library: each command is a function from a repository to
//! a result, and `run` maps a parsed command line onto them. The binary only parses arguments,
//! picks the output streams and turns the outcome into an exit code.

pub mod adr;
pub mod agent;
pub mod check;
pub mod cli;
mod codebases;
pub mod curate;
pub mod curation;
pub mod diff;
pub mod error;
pub mod exit;
pub mod facts;
pub mod filter;
pub mod impact;
pub mod init;
pub mod invariants;
pub mod layer;
pub mod narrate;
pub mod plan;
pub mod plans;
pub mod projects;
pub mod prompt;
pub mod releases;
pub mod remote;
pub mod repo;
pub mod report;
pub mod rules;
pub mod scan;
pub mod serve;
pub mod sync;

use std::io::{IsTerminal, Write};
use std::path::Path;

use cel_app::{BranchName, Services, StoreEnv, StoreSpec};

use cel_core::format_schemas;
use serde::Serialize;

pub use cli::{Cli, Command};
pub use error::Error;
pub use repo::Repo;
pub use report::Reporter;

use crate::cli::{BackendCommand, InvariantsCommand};

/// Who locks are taken as when the environment names nobody.
const FALLBACK_LOCK_OWNER: &str = "cel";
use crate::diff::DiffFormat;
use crate::exit::{EXIT_FINDINGS, EXIT_OK};

/// Writes `value` as pretty JSON with a trailing newline. Going through `Value` sorts every
/// object's keys, so output does not depend on struct field order.
fn print_json(out: &mut dyn Write, value: &impl Serialize) -> Result<(), Error> {
    let text = serde_json::to_string_pretty(&serde_json::to_value(value)?)?;
    writeln!(out, "{text}").map_err(Error::Output)
}

/// Registers the repository with the cel server, asking about a name clash when a person is there
/// to answer.
fn register_project(
    repo: &Repo,
    facts: &facts::RepoFacts,
    args: &cli::InitArgs,
    env: &StoreEnv,
    reporter: &Reporter,
) -> Result<(), Error> {
    let toplevel =
        repo.toplevel().canonicalize().map_err(|source| Error::Io { path: repo.toplevel().to_owned(), source })?;
    let manifest = init::default_manifest(facts)?;
    let inferred = cel_app::suggest_project_name(&toplevel, Some(&manifest.project().name));
    let choice = args.name.as_deref().map_or(projects::NameChoice::Inferred(&inferred), projects::NameChoice::Explicit);
    let stdin = std::io::stdin();
    let is_terminal = stdin.is_terminal();
    let (mut input, mut prompts) = (stdin.lock(), std::io::stderr());
    let terminal = is_terminal.then_some(projects::Terminal { input: &mut input, output: &mut prompts });
    let registration = projects::register(env, &toplevel, choice, terminal)?;
    projects::report(&registration, reporter);
    Ok(())
}

fn print_text(out: &mut dyn Write, text: &str) -> Result<(), Error> {
    out.write_all(text.as_bytes()).map_err(Error::Output)
}

/// Runs one command. Results go to `out`, diagnostics to `reporter`. Returns the exit code the
/// command earned: 0, or 1 when it found problems; failures to run are errors.
pub fn run(
    cli: &Cli,
    out: &mut dyn Write,
    reporter: &Reporter,
    services: Services,
    env: &StoreEnv,
) -> Result<u8, Error> {
    if let Command::Schema(args) = &cli.command {
        return schema(args.kind, out);
    }
    if let Some(command) = cli.command.narration() {
        let stdin = std::io::stdin();
        let is_terminal = stdin.is_terminal();
        let start = cli.repo.as_deref().or(cli.project.as_deref()).unwrap_or(Path::new("."));
        let default_server = projects::default_server_url(env, start).unwrap_or_else(|e| {
            reporter.warn(&format!("could not read the project registry ({e}); using the single-project server URL"));
            narrate::DEFAULT_SERVER_URL.to_owned()
        });
        return narrate::run(command, out, &mut stdin.lock(), is_terminal, &default_server);
    }
    if let Command::Serve(args) = &cli.command
        && args.all
    {
        // The registry names the projects, so no repository is opened.
        if cli.repo.is_some() || cli.project.is_some() || cli.store.is_some() || cli.branch.is_some() {
            return Err(Error::Usage(
                "serve --all serves the registry: drop --repo, --project, --store and --branch".into(),
            ));
        }
        let config = serve::registry_config(args, env)?;
        serve::serve(&config, reporter)?;
        return Ok(EXIT_OK);
    }
    if let Command::Projects { command } = &cli.command {
        // The registry lives in the user's config directory; only `add` looks at a repository.
        let start = cli.repo.as_deref().or(cli.project.as_deref()).unwrap_or(Path::new("."));
        let stdin = std::io::stdin();
        let is_terminal = stdin.is_terminal();
        let (mut input, mut prompts) = (stdin.lock(), std::io::stderr());
        let terminal = is_terminal.then_some(projects::Terminal { input: &mut input, output: &mut prompts });
        return projects::run(command, start, env, services, terminal, out, reporter);
    }
    let store: Option<StoreSpec> = cli.store.as_deref().map(str::parse).transpose()?;
    if let Command::Backend { command } = &cli.command {
        // Choosing a store must work while the chosen one is broken, so the store is not opened.
        let project = Repo::open(cli.repo.as_deref().or(cli.project.as_deref()).unwrap_or(Path::new(".")), services)?;
        return match command {
            BackendCommand::Show => {
                remote::backend_show(&project, store.as_ref(), cli.repo.is_some(), env, out, reporter)
            }
            BackendCommand::Set(args) => remote::backend_set(&project, &args.spec, args.committed, env, out),
        };
    }
    if let Command::Plans { command } = &cli.command {
        // Plans live in the git directory, so they work with no model store and no .cel/.
        let project = Repo::open(cli.repo.as_deref().or(cli.project.as_deref()).unwrap_or(Path::new(".")), services)?;
        return plans::run(&project, command, out);
    }
    if let Command::Releases { command } = &cli.command {
        // Releases live beside plans in the git directory, so they need no model store either.
        let project = Repo::open(cli.repo.as_deref().or(cli.project.as_deref()).unwrap_or(Path::new(".")), services)?;
        return releases::run(&project, command, out);
    }
    let repo = match &cli.repo {
        Some(path) => Repo::open(path, services)?,
        None => {
            let branch: Option<BranchName> = cli.branch.as_deref().map(str::parse).transpose()?;
            Repo::open_resolved(
                cli.project.as_deref().unwrap_or(Path::new(".")),
                store.as_ref(),
                branch,
                env,
                services,
            )?
        }
    };
    let owner = lock_owner(env, reporter);
    match &cli.command {
        Command::Init(args) => {
            // First, so running init again in a repository that already has a model still ensures
            // the refspecs before it refuses to overwrite the model.
            if repo.store().refs_in_project() {
                init::add_cel_refspecs(&repo, reporter)?;
            }
            let facts = scan::scan(&repo, reporter)?;
            let written = init::init(&repo, &facts);
            // An initialised repository registers too, which is how a project that predates the
            // registry joins; any other failure leaves the project unregistered.
            let initialised = matches!(written, Ok(_) | Err(Error::AlreadyExists(_)));
            if let Ok(paths) = &written {
                for path in paths {
                    print_text(out, &format!("{path}\n"))?;
                }
            }
            if initialised && !args.no_register {
                register_project(&repo, &facts, args, env, reporter)?;
            }
            written.map(|_| EXIT_OK)
        }
        Command::Scan => {
            print_json(out, &scan::scan(&repo, reporter)?)?;
            Ok(EXIT_OK)
        }
        Command::Plan => {
            let plan = plan::compute_plan(&repo, reporter)?;
            let path = plan::store_plan(&repo, &plan)?;
            reporter.note(&format!("plan stored at {}", path.display()));
            print_json(out, &plan)?;
            Ok(EXIT_OK)
        }
        Command::Check(args) => {
            let mode = if args.ci { check::CheckMode::Ci } else { check::CheckMode::Standard };
            if !args.layers.is_empty() {
                let selection = args.rules.clone().flatten().unwrap_or(rules::RuleSelection::All);
                let report =
                    check::check_layers(&repo, reporter, &args.layers, &selection, args.rules_dir.as_deref(), mode)?;
                if args.wants_json() {
                    print_json(out, &report)?;
                } else {
                    print_text(out, &report.render_text())?;
                }
                return Ok(if report.passes() { EXIT_OK } else { EXIT_FINDINGS });
            }
            if let Some(selection) = &args.rules {
                let selection = selection.clone().unwrap_or(rules::RuleSelection::All);
                let report = check::check_rules(
                    &repo,
                    reporter,
                    &selection,
                    args.rules_dir.as_deref(),
                    args.packs_dir.as_deref(),
                    mode,
                )?;
                if args.wants_json() {
                    print_json(out, &report)?;
                } else {
                    print_text(out, &report.render_text())?;
                }
                return Ok(if report.passes() { EXIT_OK } else { EXIT_FINDINGS });
            }
            let report = check::check(&repo, reporter, mode)?;
            if args.wants_json() {
                print_json(out, &report)?;
            } else {
                print_text(out, &report.render_text())?;
            }
            Ok(if report.passes() { EXIT_OK } else { EXIT_FINDINGS })
        }
        Command::Diff(args) => {
            let report = match (&args.layer, args.revisions.as_slice()) {
                (Some(layer), []) => diff::diff_layer(&repo, None, layer)?,
                (Some(layer), [base]) => diff::diff_layer(&repo, Some(base), layer)?,
                (Some(_), _) => return Err(Error::Usage("diff --layer takes at most one revision, the base".into())),
                (None, [head]) => diff::diff_revisions(&repo, None, head, reporter)?,
                (None, [base, head]) => diff::diff_revisions(&repo, Some(base), head, reporter)?,
                (None, _) => return Err(Error::Usage("diff takes one or two revisions".into())),
            };
            match args.format() {
                DiffFormat::Text => print_text(out, &report.render_text())?,
                DiffFormat::Json => print_json(out, &report)?,
                DiffFormat::Markdown => print_text(out, &report.render_markdown())?,
            }
            Ok(EXIT_OK)
        }
        Command::Impact(args) => {
            let (base, head) = match args.revisions.as_slice() {
                [head] => (None, head.as_str()),
                [base, head] => (Some(base.as_str()), head.as_str()),
                _ => return Err(Error::InvalidConfig("impact takes one or two revisions".into())),
            };
            let report = impact::impact_revisions(&repo, base, head, args.codebase.as_deref(), reporter)?;
            if args.json {
                print_json(out, &report)?;
            } else {
                print_text(out, &report.render_text())?;
            }
            Ok(EXIT_OK)
        }
        Command::Sync(args) => {
            let report = sync::sync(&repo, args.apply, reporter)?;
            if args.json {
                print_json(out, &report)?;
            } else {
                print_text(out, &report.render_text())?;
            }
            Ok(if report.has_unresolved() { EXIT_FINDINGS } else { EXIT_OK })
        }
        Command::Curate(args) => {
            let options = curate::CurateOptions {
                selection: match &args.unit {
                    Some(unit) => curate::Selection::One(unit.clone()),
                    None => curate::Selection::All,
                },
                update: args.update,
                dry_run: args.dry_run,
                config: curation::CurateConfig::default(),
            };
            let runner = command_runner(&repo, &args.agent)?;
            print_curation(out, &curate::curate(&repo, &options, &runner, reporter)?, args.json)
        }
        Command::Invariants { command: InvariantsCommand::Export } => {
            print_json(out, &invariants::export(&curate::load_project(&repo)?.model))?;
            Ok(EXIT_OK)
        }
        Command::Invariants { command: InvariantsCommand::Import(args) }
            if args.file.extension() == Some("json".as_ref()) =>
        {
            let report = invariants::import_set(&args.file, args.replace, args.dry_run, &repo)?;
            print_curation(out, &report, args.json)
        }
        Command::Invariants { command: InvariantsCommand::Import(args) } if args.replace => {
            Err(Error::Usage("--replace needs a .json file written by `cel invariants export`".into()))
        }
        Command::Invariants { command: InvariantsCommand::Import(args) } => {
            let runner = command_runner(&repo, &args.agent)?;
            let config = curation::CurateConfig::default();
            let report = invariants::import(&repo, &args.file, args.dry_run, &config, &runner, reporter)?;
            print_curation(out, &report, args.json)
        }
        Command::Adr { command } => adr::run(&repo, command, out),
        Command::Serve(args) => {
            let config = serve::server_config(&repo, cli, args, env)?;
            serve::serve(&config, reporter)?;
            Ok(EXIT_OK)
        }
        Command::Layer { command } => layer::run(&repo, command, out, reporter),
        Command::Codebases { command } => codebases::run(&repo, command, out, reporter),
        Command::Projects { .. } => Err(Error::InvalidConfig("projects is answered before the store is opened".into())),
        Command::Plans { .. } => Err(Error::InvalidConfig("plans is answered before the store is opened".into())),
        Command::Releases { .. } => Err(Error::InvalidConfig("releases is answered before the store is opened".into())),
        Command::Backend { .. } => Err(Error::InvalidConfig("backend is answered before the store is opened".into())),
        Command::Pull(args) => remote::pull(&repo, &owner, args.theirs, out),
        Command::Push => remote::push(&repo, &owner, out),
        Command::Status(args) => remote::status(&repo, &owner, args.json, args.fetch, out),
        Command::DeleteModel => remote::delete_model(&repo, &owner, out),
        Command::ForceUnlock(args) => remote::force_unlock(&repo, &owner, &args.id, out),
        Command::Export(args) => remote::export(&repo, &args.dir, out, reporter),
        Command::Import(args) => remote::import(&repo, &owner, &args.dir, args.replace, out, reporter),
        Command::Schema(_) => Err(Error::InvalidConfig("schema is answered before the repository is opened".into())),
        Command::Describe(_) | Command::Annotate(_) | Command::Annotations(_) | Command::Annotation { .. } => {
            Err(Error::InvalidConfig("narration commands are answered before the repository is opened".into()))
        }
    }
}

/// Who a lock on a shared model is taken as: the login name, so a teammate who finds it knows whom
/// to ask.
fn lock_owner(env: &StoreEnv, reporter: &Reporter) -> String {
    env.user.clone().unwrap_or_else(|| {
        reporter.note(&format!("no login name in USER or USERNAME: locks are taken as {FALLBACK_LOCK_OWNER}"));
        FALLBACK_LOCK_OWNER.to_owned()
    })
}

/// Prints one schema, or all of them as one JSON object keyed by kind.
fn schema(kind: Option<cli::SchemaKind>, out: &mut dyn Write) -> Result<u8, Error> {
    let mut schemas = format_schemas();
    match kind {
        None => print_json(out, &schemas)?,
        Some(kind) => {
            let one = schemas.remove(kind.key()).ok_or_else(|| Error::UnknownSchema(kind.key().to_string()))?;
            print_json(out, &one)?;
        }
    }
    Ok(EXIT_OK)
}

fn command_runner(repo: &Repo, args: &cli::AgentArgs) -> Result<agent::CommandRunner, Error> {
    let path = agent::config_path(args.agent_config.as_deref(), &|name| std::env::var_os(name))?;
    Ok(agent::CommandRunner::new(agent::AgentConfig::load(&path)?, repo.toplevel().to_path_buf()))
}

fn print_curation(out: &mut dyn Write, report: &curate::CurateReport, json: bool) -> Result<u8, Error> {
    if json {
        print_json(out, report)?;
    } else {
        print_text(out, &report.render_text()?)?;
    }
    Ok(if report.failed() { EXIT_FINDINGS } else { EXIT_OK })
}
