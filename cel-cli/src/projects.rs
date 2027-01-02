//! `cel projects` and the registration `cel init` does: which repositories one cel server hosts.
//!
//! The registry (`cel_app::ProjectRegistry`) only records a name and a repository path per project.
//! Where a project keeps its model stays the business of its own configuration.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use cel_app::{ProjectEntry, ProjectRegistry, RegistryConflict, Services, StoreEnv, suggest_project_name};
use cel_core::validate_plan_name;
use serde_json::{Value, json};

use crate::cli::{CheckFormat, ProjectsAddArgs, ProjectsCommand, ProjectsShowArgs};
use crate::error::Error;
use crate::exit::EXIT_OK;
use crate::narrate::{DEFAULT_SERVER_ORIGIN, DEFAULT_SERVER_URL};
use crate::repo::Repo;
use crate::report::Reporter;
use crate::{print_json, print_text};

/// The path under a project's name where its MCP endpoint lives on the server.
const MCP_SEGMENT: &str = "mcp";
/// What a person types at the name prompt to leave the project unregistered.
const SKIP_ANSWER: &str = "-";

/// Where a project name comes from.
#[derive(Clone, Copy, Debug)]
pub enum NameChoice<'a> {
    /// Worked out from the repository; a clash with another project is asked about.
    Inferred(&'a str),
    /// Given by the person; a clash with another project is an error, not a question.
    Explicit(&'a str),
}

/// A person who can be asked a question.
pub struct Terminal<'a> {
    pub input: &'a mut dyn BufRead,
    pub output: &'a mut dyn Write,
}

/// What registering did.
#[derive(Debug, PartialEq, Eq)]
pub enum Registration {
    Added(ProjectEntry),
    /// The project was registered already under this entry.
    Unchanged(ProjectEntry),
    /// The person chose not to register it.
    Skipped,
    /// There is no user config directory to keep a registry in.
    NoConfigDir,
}

/// The server's UI and MCP URLs of the project `name`. A project name holds only
/// `[A-Za-z0-9._-]`, so it needs no escaping in a path.
pub fn project_urls(name: &str) -> (String, String) {
    (format!("{DEFAULT_SERVER_ORIGIN}/p/{name}/"), format!("{DEFAULT_SERVER_ORIGIN}/p/{name}/{MCP_SEGMENT}"))
}

fn registry_file(env: &StoreEnv) -> Result<PathBuf, Error> {
    ProjectRegistry::path(env).ok_or(Error::App(cel_app::Error::NoUserConfigDir))
}

fn check_name(name: &str) -> Result<(), Error> {
    validate_plan_name(name).map_err(|e| Error::Usage(format!("invalid project name: {e}")))
}

/// The registered project whose repository holds `start`: the deepest one when several do.
fn project_of<'a>(registry: &'a ProjectRegistry, start: &Path) -> Option<&'a ProjectEntry> {
    let start = start.canonicalize().ok()?;
    registry.entries().iter().filter(|entry| start.starts_with(&entry.path)).max_by_key(|e| e.path.components().count())
}

/// The MCP endpoint a narration command talks to when it is given none: the registered project's
/// own, else the single-project endpoint.
pub fn default_server_url(env: &StoreEnv, start: &Path) -> Result<String, Error> {
    let Some(file) = ProjectRegistry::path(env) else {
        return Ok(DEFAULT_SERVER_URL.to_owned());
    };
    let registry = ProjectRegistry::load(&file)?;
    Ok(project_of(&registry, start).map_or_else(|| DEFAULT_SERVER_URL.to_owned(), |entry| project_urls(&entry.name).1))
}

/// A name based on `base` that no project holds.
fn free_name(registry: &ProjectRegistry, base: &str) -> String {
    (2..).map(|n| format!("{base}-{n}")).find(|name| registry.get(name).is_none()).expect("an unbounded range")
}

fn taken_message(name: &str, holder: &Path) -> String {
    format!("the project name {name:?} is already used by {}", holder.display())
}

/// Asks for another name until the answer is valid. `None` means the person skipped (or the input
/// ended).
fn ask_name(
    terminal: &mut Terminal<'_>,
    registry: &ProjectRegistry,
    taken: &str,
    holder: &Path,
) -> Result<Option<String>, Error> {
    let suggestion = free_name(registry, taken);
    let say = |output: &mut dyn Write, text: String| write!(output, "{text}").map_err(Error::Output);
    say(terminal.output, format!("cel: {}.\n", taken_message(taken, holder)))?;
    loop {
        say(terminal.output, format!("Name for this project (Enter for {suggestion:?}, {SKIP_ANSWER:?} to skip): "))?;
        terminal.output.flush().map_err(Error::Output)?;
        let mut line = String::new();
        if terminal.input.read_line(&mut line).map_err(Error::Output)? == 0 {
            return Ok(None);
        }
        let answer = line.trim();
        let name = match answer {
            "" => suggestion.clone(),
            SKIP_ANSWER => return Ok(None),
            other => other.to_owned(),
        };
        if let Err(e) = validate_plan_name(&name) {
            say(terminal.output, format!("cel: {e}\n"))?;
        } else if registry.get(&name).is_some() {
            say(terminal.output, format!("cel: {name:?} is taken too\n"))?;
        } else {
            return Ok(Some(name));
        }
    }
}

/// Registers the repository at `path` (its absolute top level) in the user's registry.
///
/// An inferred name for a path that is registered already changes nothing, so running `cel init`
/// again is harmless. Another project holding the inferred name is asked about on `terminal`; with
/// none, or for an explicit name, it fails with `Refused`. An explicit name for a path registered
/// under another name renames it.
pub fn register(
    env: &StoreEnv,
    path: &Path,
    choice: NameChoice<'_>,
    mut terminal: Option<Terminal<'_>>,
) -> Result<Registration, Error> {
    let Some(file) = ProjectRegistry::path(env) else {
        return Ok(Registration::NoConfigDir);
    };
    let mut registry = ProjectRegistry::load(&file)?;
    let (mut name, explicit) = match choice {
        NameChoice::Inferred(name) => (name.to_owned(), false),
        NameChoice::Explicit(name) => (name.to_owned(), true),
    };
    check_name(&name)?;
    if !explicit && let Some(existing) = registry.by_path(path) {
        return Ok(Registration::Unchanged(existing.clone()));
    }
    loop {
        let entry = ProjectEntry { name: name.clone(), path: path.to_path_buf(), repo: None, store: None, push: None };
        match registry.add(entry.clone()) {
            Ok(()) => {
                registry.save(&file)?;
                return Ok(Registration::Added(entry));
            }
            Err(RegistryConflict::PathRegistered { name: old }) if explicit => {
                registry.remove(&old);
            }
            Err(RegistryConflict::SettingsDiffer { name: old })
            | Err(RegistryConflict::PathRegistered { name: old }) => {
                let entry =
                    registry.get(&old).cloned().ok_or_else(|| Error::Refused(format!("project {old} vanished")))?;
                return Ok(Registration::Unchanged(entry));
            }
            Err(RegistryConflict::NameTaken { name: taken, path: holder }) => {
                let refusal = || {
                    Error::Refused(format!(
                        "{}; pass --name to pick another name or --no-register to skip registering",
                        taken_message(&taken, &holder)
                    ))
                };
                let Some(terminal) = terminal.as_mut().filter(|_| !explicit) else {
                    return Err(refusal());
                };
                match ask_name(terminal, &registry, &taken, &holder)? {
                    Some(answer) => name = answer,
                    None => return Ok(Registration::Skipped),
                }
            }
        }
    }
}

/// Tells the person what registering did, and where the project's pages and agents connect.
pub fn report(registration: &Registration, reporter: &Reporter) {
    match registration {
        Registration::Added(entry) | Registration::Unchanged(entry) => {
            let (ui, mcp) = project_urls(&entry.name);
            let verb = if matches!(registration, Registration::Added(_)) { "registered" } else { "already registered" };
            reporter.note(&format!("{verb} project {} (UI {ui}, MCP {mcp})", entry.name));
        }
        Registration::Skipped => reporter.note("project not registered with the cel server"),
        Registration::NoConfigDir => {
            reporter.note("no user config directory (set XDG_CONFIG_HOME or HOME); project not registered");
        }
    }
}

/// `cel projects`.
pub fn run(
    command: &ProjectsCommand,
    start: &Path,
    env: &StoreEnv,
    services: Services,
    terminal: Option<Terminal<'_>>,
    out: &mut dyn Write,
    reporter: &Reporter,
) -> Result<u8, Error> {
    match command {
        ProjectsCommand::List(args) => list(env, args.format, out),
        ProjectsCommand::Add(args) => add(args, start, env, services, terminal, out, reporter),
        ProjectsCommand::Remove(args) => remove(&args.name, env, out),
        ProjectsCommand::Show(args) => show(args, start, env, out),
    }
}

fn entry_json(entry: &ProjectEntry) -> Value {
    let (ui, mcp) = project_urls(&entry.name);
    json!({ "name": entry.name, "path": entry.path, "ui_url": ui, "mcp_url": mcp })
}

fn list(env: &StoreEnv, format: CheckFormat, out: &mut dyn Write) -> Result<u8, Error> {
    let registry = ProjectRegistry::load(&registry_file(env)?)?;
    match format {
        CheckFormat::Json => {
            print_json(out, &json!({ "projects": registry.entries().iter().map(entry_json).collect::<Vec<_>>() }))?;
        }
        CheckFormat::Text => {
            let text: String =
                registry.entries().iter().map(|e| format!("{}  {}\n", e.name, e.path.display())).collect();
            print_text(out, &text)?;
        }
    }
    Ok(EXIT_OK)
}

fn add(
    args: &ProjectsAddArgs,
    start: &Path,
    env: &StoreEnv,
    services: Services,
    terminal: Option<Terminal<'_>>,
    out: &mut dyn Write,
    reporter: &Reporter,
) -> Result<u8, Error> {
    let repo = Repo::open(args.path.as_deref().unwrap_or(start), services)?;
    let toplevel =
        repo.toplevel().canonicalize().map_err(|source| Error::Io { path: repo.toplevel().to_owned(), source })?;
    let inferred = suggest_project_name(&toplevel, None);
    let choice = args.name.as_deref().map_or(NameChoice::Inferred(&inferred), NameChoice::Explicit);
    let registration = register(env, &toplevel, choice, terminal)?;
    if registration == Registration::NoConfigDir {
        return Err(Error::App(cel_app::Error::NoUserConfigDir));
    }
    report(&registration, reporter);
    if let Registration::Added(entry) | Registration::Unchanged(entry) = &registration {
        print_text(out, &format!("{}\n", entry.name))?;
    }
    Ok(EXIT_OK)
}

fn remove(name: &str, env: &StoreEnv, out: &mut dyn Write) -> Result<u8, Error> {
    let file = registry_file(env)?;
    let mut registry = ProjectRegistry::load(&file)?;
    if !registry.remove(name) {
        return Err(Error::Refused(format!("no project named {name:?}")));
    }
    registry.save(&file)?;
    print_text(out, &format!("removed {name}\n"))?;
    Ok(EXIT_OK)
}

fn show(args: &ProjectsShowArgs, start: &Path, env: &StoreEnv, out: &mut dyn Write) -> Result<u8, Error> {
    let registry = ProjectRegistry::load(&registry_file(env)?)?;
    let entry = match &args.name {
        Some(name) => registry.get(name),
        None => project_of(&registry, start),
    }
    .ok_or_else(|| match &args.name {
        Some(name) => Error::Refused(format!("no project named {name:?}")),
        None => {
            Error::Refused("this directory is not in a registered project; run cel init or cel projects add".into())
        }
    })?;
    match args.format {
        CheckFormat::Json => print_json(out, &entry_json(entry))?,
        CheckFormat::Text => {
            let (ui, mcp) = project_urls(&entry.name);
            print_text(out, &format!("{}\npath: {}\nui:   {ui}\nmcp:  {mcp}\n", entry.name, entry.path.display()))?;
        }
    }
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry_with(entries: &[(&str, &str)]) -> ProjectRegistry {
        let text: String =
            entries.iter().map(|(n, p)| format!("[[project]]\nname = \"{n}\"\npath = \"{p}\"\n")).collect();
        ProjectRegistry::parse(&text).expect("registry")
    }

    fn answers(input: &str) -> Vec<String> {
        // Drives the prompt with a scripted terminal and returns what it printed and chose.
        let registry = registry_with(&[("api", "/work/api"), ("api-2", "/work/api2")]);
        let mut output = Vec::new();
        let mut reader = input.as_bytes();
        let mut terminal = Terminal { input: &mut reader, output: &mut output };
        let chosen = ask_name(&mut terminal, &registry, "api", Path::new("/work/api")).expect("asked");
        vec![chosen.unwrap_or_else(|| "<skip>".to_owned()), String::from_utf8(output).expect("utf8")]
    }

    #[test]
    fn test_prompt_suggests_the_next_free_name_and_accepts_a_typed_one() {
        let enter = answers("\n");
        assert_eq!(enter[0], "api-3", "api-2 is taken too");
        assert!(enter[1].contains("already used by /work/api"), "{}", enter[1]);
        assert_eq!(answers("web\n")[0], "web");
    }

    #[test]
    fn test_prompt_skips_on_dash_and_on_end_of_input_and_asks_again_for_bad_names() {
        assert_eq!(answers("-\n")[0], "<skip>");
        assert_eq!(answers("")[0], "<skip>");
        let retry = answers("../x\napi-2\nok\n");
        assert_eq!(retry[0], "ok");
        assert!(retry[1].contains("invalid plan name") || retry[1].contains("must"), "{}", retry[1]);
        assert!(retry[1].contains("taken too"), "{}", retry[1]);
    }

    #[test]
    fn test_project_of_picks_the_deepest_repository_containing_the_directory() {
        let dir = tempfile::tempdir().expect("dir");
        let outer = dir.path().canonicalize().expect("canonical");
        let inner = outer.join("inner");
        std::fs::create_dir(&inner).expect("mkdir");
        let text = format!(
            "[[project]]\nname = \"outer\"\npath = \"{}\"\n[[project]]\nname = \"inner\"\npath = \"{}\"\n",
            outer.display(),
            inner.display()
        );
        let registry = ProjectRegistry::parse(&text).expect("registry");
        assert_eq!(project_of(&registry, &inner).map(|e| e.name.as_str()), Some("inner"));
        assert_eq!(project_of(&registry, &outer).map(|e| e.name.as_str()), Some("outer"));
        assert_eq!(project_of(&registry, Path::new("/nonexistent-cel-test")), None);
    }

    #[test]
    fn test_default_server_url_is_the_legacy_endpoint_without_a_registry_entry() {
        assert_eq!(DEFAULT_SERVER_URL, format!("{DEFAULT_SERVER_ORIGIN}/mcp"));
        let (ui, mcp) = project_urls("api");
        assert_eq!((ui.as_str(), mcp.as_str()), ("http://127.0.0.1:7878/p/api/", "http://127.0.0.1:7878/p/api/mcp"));
    }
}
